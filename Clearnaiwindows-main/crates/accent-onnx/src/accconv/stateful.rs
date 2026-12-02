//! ONNX graphs with explicit recurrent states (acc_conv `ort_stateful.py`): one main input, one main output, and
//! state pairs (input name -> output name) whose outputs feed the next run's inputs. Pairs and initial values come
//! from `FrameProcessorCfg.json`; without them every input `X` that has an output `X_out` is a state starting at 0.

use crate::ort_util::{make_session, view, Feed, Tensor32};
use ort::session::{Session, SessionInputValue};

use ort::value::{TensorElementType, TensorRef, ValueType};
use serde_json::Value;
use std::borrow::Cow;
use std::path::Path;
use std::time::{Duration, Instant};

/// One state tensor: f32 (almost all), or int64 (ppg2wav keeps a step counter).
#[derive(Clone, Debug)]
pub enum State {
    F32(Tensor32),
    I64 { shape: Vec<i64>, data: Vec<i64> },
}

impl State {
    fn len(&self) -> usize {
        match self {
            State::F32(t) => t.data.len(),
            State::I64 { data, .. } => data.len(),
        }
    }
    fn shape(&self) -> &[i64] {
        match self {
            State::F32(t) => &t.shape,
            State::I64 { shape, .. } => shape,
        }
    }
    fn view(&self) -> Result<SessionInputValue<'_>, String> {
        match self {
            State::F32(t) => t.view(),
            State::I64 { shape, data } => {
                let t = TensorRef::from_array_view((shape.clone(), data.as_slice())).map_err(|e| e.to_string())?;
                Ok(SessionInputValue::from(t))
            }
        }
    }
    fn zeros_like(sess: &Session, name: &str) -> Result<Self, String> {
        let shape = fixed_shape(sess, name, true)?;
        let n = shape.iter().product::<i64>() as usize;
        Ok(if is_i64(sess, name)? { State::I64 { shape, data: vec![0; n] } } else { State::F32(Tensor32 { shape, data: vec![0.0; n] }) })
    }
}

fn is_i64(sess: &Session, name: &str) -> Result<bool, String> {
    let o = sess.inputs().iter().find(|o| o.name() == name).ok_or_else(|| format!("no input '{name}'"))?;
    match o.dtype() {
        ValueType::Tensor { ty: TensorElementType::Float32, .. } => Ok(false),
        ValueType::Tensor { ty: TensorElementType::Int64, .. } => Ok(true),
        other => Err(format!("state '{name}' has an unsupported type {other:?}")),
    }
}

pub struct StatefulModel {
    pub sess: Session,
    main_in: String,
    main_in_shape: Vec<i64>,
    main_out: String,
    /// (input name, output name) per state.
    pub pairs: Vec<(String, String)>,
    initial: Vec<State>,
    state: Vec<State>,
    busy: Duration,
}

fn fixed_shape(sess: &Session, name: &str, input: bool) -> Result<Vec<i64>, String> {
    let list = if input { sess.inputs() } else { sess.outputs() };
    let o = list.iter().find(|o| o.name() == name).ok_or_else(|| format!("no tensor '{name}'"))?;
    let shape = o.dtype().tensor_shape().ok_or_else(|| format!("'{name}' is not a tensor"))?;
    if shape.iter().any(|&d| d < 0) {
        return Err(format!("'{name}' has a dynamic shape {:?}", &shape[..]));
    }
    Ok(shape.to_vec())
}

/// Every number in a (possibly nested) JSON array, in order.
pub fn flatten_json(v: &Value, out: &mut Vec<f64>) -> Result<(), String> {
    match v {
        Value::Array(a) => a.iter().try_for_each(|x| flatten_json(x, out)),
        Value::Number(n) => {
            out.push(n.as_f64().ok_or("bad number")?);
            Ok(())
        }
        _ => Err("initial state holds a non-number".into()),
    }
}

impl StatefulModel {
    /// `config`: `(pairs, initial values)` from FrameProcessorCfg.json, or `None` for the `X` / `X_out` convention.
    pub fn load(path: &Path, threads: usize, config: Option<(&Value, &Value)>) -> Result<Self, String> {
        let sess = make_session(path, threads)?;
        let ins: Vec<String> = sess.inputs().iter().map(|o| o.name().to_string()).collect();
        let outs: Vec<String> = sess.outputs().iter().map(|o| o.name().to_string()).collect();
        let (pairs, initial): (Vec<(String, String)>, Vec<State>) = match config {
            Some((map, init)) => {
                let map = map.as_array().ok_or("state mapping is not a list")?;
                let init = init.as_array().ok_or("initial states are not a list")?;
                if map.len() != init.len() {
                    return Err(format!("{}: {} state pairs but {} initial states", path.display(), map.len(), init.len()));
                }
                let mut pairs = Vec::new();
                let mut initial = Vec::new();
                for (m, v) in map.iter().zip(init) {
                    let pair = m.as_array().filter(|p| p.len() == 2).ok_or("state pair is not [in, out]")?;
                    let name = |i: usize| pair[i].as_str().map(str::to_string).ok_or("state name is not text");
                    let (i, o) = (name(0)?, name(1)?);
                    let shape = fixed_shape(&sess, &i, true)?;
                    let mut data = Vec::new();
                    flatten_json(v, &mut data)?;
                    let want: i64 = shape.iter().product();
                    if data.len() as i64 != want {
                        return Err(format!("{}: initial state '{i}' has {} values, shape {shape:?}", path.display(), data.len()));
                    }
                    initial.push(if is_i64(&sess, &i)? {
                        State::I64 { shape, data: data.iter().map(|&v| v as i64).collect() }
                    } else {
                        State::F32(Tensor32 { shape, data: data.iter().map(|&v| v as f32).collect() })
                    });
                    pairs.push((i, o));
                }
                (pairs, initial)
            }
            None => {
                let mut pairs = Vec::new();
                let mut initial = Vec::new();
                for i in &ins {
                    let o = format!("{i}_out");
                    if outs.contains(&o) {
                        initial.push(State::zeros_like(&sess, i)?);
                        pairs.push((i.clone(), o));
                    }
                }
                (pairs, initial)
            }
        };
        let main_ins: Vec<&String> = ins.iter().filter(|n| !pairs.iter().any(|(i, _)| i == *n)).collect();
        let main_outs: Vec<&String> = outs.iter().filter(|n| !pairs.iter().any(|(_, o)| o == *n)).collect();
        if main_ins.len() != 1 || main_outs.len() != 1 {
            return Err(format!("{}: expected one main input/output, got {main_ins:?} / {main_outs:?}", path.display()));
        }
        let (main_in, main_out) = (main_ins[0].clone(), main_outs[0].clone());
        let main_in_shape = fixed_shape(&sess, &main_in, true)?;
        Ok(Self { sess, main_in, main_in_shape, main_out, pairs, state: initial.clone(), initial, busy: Duration::ZERO })
    }

    pub fn reset(&mut self) {
        self.state = self.initial.clone();
    }

    /// Continue from these states (in pair order) instead of the initial ones.
    pub fn set_states(&mut self, states: Vec<Tensor32>) -> Result<(), String> {
        if states.len() != self.pairs.len() {
            return Err(format!("{} states for {} pairs", states.len(), self.pairs.len()));
        }
        let mut next = Vec::with_capacity(states.len());
        for (s, i) in states.into_iter().zip(&self.initial) {
            match i {
                State::F32(t) if t.data.len() == s.data.len() => next.push(State::F32(Tensor32 { shape: t.shape.clone(), data: s.data })),
                _ => return Err("state type or size mismatch".into()),
            }
        }
        self.state = next;
        Ok(())
    }

    pub fn main_output_name(&self) -> &str {
        &self.main_out
    }

    /// One run: `main` (reshaped to the declared input shape) in, main output out; states advance.
    pub fn process(&mut self, main: &[f32]) -> Result<Vec<f32>, String> {
        if main.len() as i64 != self.main_in_shape.iter().product::<i64>() {
            return Err(format!("'{}' expects {:?}, got {} values", self.main_in, self.main_in_shape, main.len()));
        }
        let t0 = Instant::now();
        let mut feed: Feed = vec![(Cow::Borrowed(self.main_in.as_str()), view(&self.main_in_shape, main)?)];
        for ((i, _), s) in self.pairs.iter().zip(&self.state) {
            feed.push((Cow::Borrowed(i.as_str()), s.view()?));
        }
        let out = self.sess.run(feed).map_err(|e| e.to_string())?;
        let get = |name: &str| out.get(name).ok_or_else(|| format!("output '{name}' missing"));
        let y = get(&self.main_out)?.try_extract_tensor::<f32>().map_err(|e| e.to_string())?.1.to_vec();
        let mut next = Vec::with_capacity(self.pairs.len());
        for ((_, o), s) in self.pairs.iter().zip(&self.state) {
            let v = get(o)?;
            let st = match s {
                State::F32(_) => State::F32(Tensor32 {
                    shape: s.shape().to_vec(),
                    data: v.try_extract_tensor::<f32>().map_err(|e| e.to_string())?.1.to_vec(),
                }),
                State::I64 { .. } => State::I64 {
                    shape: s.shape().to_vec(),
                    data: v.try_extract_tensor::<i64>().map_err(|e| e.to_string())?.1.to_vec(),
                },
            };
            if st.len() != s.len() {
                return Err(format!("state '{o}' changed size"));
            }
            next.push(st);
        }
        drop(out);
        self.state = next;
        self.busy += t0.elapsed();
        Ok(y)
    }

    pub fn take_busy(&mut self) -> Duration {
        std::mem::take(&mut self.busy)
    }
}
