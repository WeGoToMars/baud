//! The bearer token agents send: 32 random bytes, base64url, kept in the OS keychain under
//! `baud/mcp` and made on first use. `[mcp] token_file` overrides it for scripted lab runs.
//! Every call here may block on the keychain: run it off the UI thread.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use rune::credentials::Credentials;

/// The keychain item's service.
const SERVICE: &str = "baud/mcp";

/// The token in the keychain, made and saved there if there's none yet.
pub fn load() -> Result<String, String> {
    let unreadable = |_| "Couldn't read its token from the keychain".to_owned();
    let saved = Credentials::system().read(SERVICE).map_err(unreadable)?;
    match saved.map(|c| String::from_utf8(c.secret().to_vec())) {
        Some(Ok(token)) if !token.is_empty() => Ok(token),
        _ => reset(),
    }
}

/// A new token, in place of the one in the keychain.
pub fn reset() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Couldn't make a token")?;
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let unsaved = |_| "Couldn't save its token in the keychain".to_owned();
    (Credentials::system().write(SERVICE, "baud", token.as_bytes())).map_err(unsaved)?;
    Ok(token)
}
