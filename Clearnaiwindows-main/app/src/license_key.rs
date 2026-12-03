//! The public half of the owner's license-signing key. It can only check keys, never make them.
//! The production key made for the license server (its secret is an encrypted file outside every repository).

pub const PUBLIC_KEY: [u8; 32] = license::PUBLIC_KEY;

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// End-to-end on this PC: `CLEARSPEAK_TEST_TOKEN=<token made by licensegen for this PC's Device Code>
    /// cargo test -p clearspeak-app --lib license_key -- --ignored`. Needs PowerShell (reads the real hardware).
    #[test]
    #[ignore]
    fn a_token_made_for_this_pc_verifies_with_the_built_in_public_key() {
        let token = std::env::var("CLEARSPEAK_TEST_TOKEN").expect("set CLEARSPEAK_TEST_TOKEN");
        crate::device_id::start_reading();
        for _ in 0..100 {
            if crate::device_id::components().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let p = license::token::verify(&token, &PUBLIC_KEY, &crate::device_id::texts(), now).expect("must verify on this PC");
        println!("verified: {} features {:?}", p.name, p.feat);
    }
}
