//! Signing in to accounts: password rules and hashing, two-factor (TOTP) codes, and the admin
//! account given in the configuration.
//!
//! Accounts live in the `users` table (see `db`). The install wizard creates the first admin
//! (see `admin::setup`). When `ANTERIA_ADMIN_PASSWORD` is set, [`apply_config`] gives the account
//! named by `ANTERIA_ADMIN_USER` (default "admin") that password at each start, makes it an
//! enabled admin and turns its two-factor sign-in off, so that an admin who lost their password
//! or their authenticator can always get back in by editing the configuration.

use crate::db::{Db, UserFields};
use crate::secrets::Cipher;
use anyhow::{anyhow, bail, Context, Result};
use argon2::password_hash::{
    rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
};
use argon2::Argon2;
use hmac::{Hmac, Mac};

/// Associated data of the sealed TOTP secret.
const MFA_SECRET: &str = "admin_mfa_secret";

/// At least 12 characters (not bytes: "éééééé" is 12 bytes but only 6 characters).
pub fn check_password(p: &str) -> Result<()> {
    if p.chars().count() < 12 {
        bail!("the password must be at least 12 characters");
    }
    Ok(())
}

/// 1 to 64 characters, not blank, without control characters.
pub fn check_username(u: &str) -> Result<()> {
    if u.trim().is_empty() || u.chars().count() > 64 || u.chars().any(char::is_control) {
        bail!("the username must be 1 to 64 characters");
    }
    Ok(())
}

/// An Argon2id hash of `p` with a fresh random salt, in the PHC string format stored in `users`.
pub fn hash_password(p: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Ok(Argon2::default()
        .hash_password(p.as_bytes(), &salt)
        .map_err(|e| anyhow!("hashing the password: {e}"))?
        .to_string())
}

/// Whether `p` matches the stored PHC `hash`. A hash that does not parse matches nothing.
pub fn verify_password(hash: &str, p: &str) -> bool {
    PasswordHash::new(hash)
        .is_ok_and(|h| Argon2::default().verify_password(p.as_bytes(), &h).is_ok())
}

/// Spend the time of a real check when there is no account, so that timing does not tell.
pub fn verify_nothing(p: &str) {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let h = DUMMY.get_or_init(|| hash_password("not the password of anyone").unwrap_or_default());
    let _ = verify_password(h, p);
}

/// The fields of a new admin account: every tool and outside service, no limits.
pub fn admin_fields(name: &str) -> UserFields {
    UserFields {
        name: name.to_string(),
        email: None,
        notes: None,
        enabled: true,
        is_admin: true,
        mfa_required: false,
        allowed_tools: crate::tools::catalog().iter().map(|t| t.name.to_string()).collect(),
        allowed_services: None,
        trusted_only: false,
        rate_per_minute: None,
        daily_requests: None,
        daily_bytes: None,
        max_response_chars: None,
    }
}

/// Create an admin account with this password hash.
pub async fn create_admin(db: &Db, name: &str, password_hash: String) -> Result<i64> {
    let id = db.create_user(admin_fields(name)).await?;
    db.set_password(id, password_hash).await?;
    Ok(id)
}

/// What [`apply_config`] changed, for the startup log.
#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    /// The account was already an enabled admin with this password and no two-factor sign-in.
    Unchanged,
    /// The account was created, or its password replaced, or made an enabled admin again.
    Set,
    /// As `Set`, and two-factor sign-in was on and is now off.
    SetMfaOff,
}

/// Make the account `username` (default "admin") an enabled admin with this password and
/// two-factor sign-in off, creating it if there is none.
pub async fn apply_config(db: &Db, username: Option<&str>, password: &str) -> Result<Applied> {
    let name = username.unwrap_or("admin");
    let Some(a) = db.sign_in_by_name(name.to_string()).await? else {
        create_admin(db, name, hash_password(password)?).await?;
        return Ok(Applied::Set);
    };
    let same = a.password_hash.as_deref().is_some_and(|h| verify_password(h, password));
    if same && a.is_admin && a.enabled && a.mfa.is_none() {
        return Ok(Applied::Unchanged);
    }
    db.restore_admin(a.id).await?;
    if !same {
        db.set_password(a.id, hash_password(password)?).await?;
    }
    Ok(if a.mfa.is_some() { Applied::SetMfaOff } else { Applied::Set })
}

// ----- TOTP (RFC 6238: HMAC-SHA1, 6 digits, 30-second steps) --------------------------

/// Length of a TOTP time step, in seconds.
pub const TOTP_STEP: i64 = 30;

/// A new 160-bit secret, base32 as authenticator apps expect it.
pub fn new_totp_secret() -> String {
    let mut raw = [0u8; 20];
    rand::Rng::fill(&mut rand::thread_rng(), &mut raw);
    data_encoding::BASE32_NOPAD.encode(&raw)
}

/// The secret's bytes from its base32 text, ignoring spaces, padding and case. Secrets shorter
/// than 80 bits are refused.
fn decode_secret(b32: &str) -> Option<Vec<u8>> {
    let clean: String =
        b32.chars().filter(|c| !c.is_whitespace() && *c != '=').collect::<String>().to_uppercase();
    data_encoding::BASE32_NOPAD.decode(clean.as_bytes()).ok().filter(|v| v.len() >= 10)
}

/// The 6-digit code for time step `step` (RFC 4226 dynamic truncation of HMAC-SHA1).
fn totp_at(secret: &[u8], step: i64) -> u32 {
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(&(step as u64).to_be_bytes());
    let h = mac.finalize().into_bytes();
    // SHA-1 gives 20 bytes; the offset is at most 15, so `o + 3` stays within them.
    let o = (h[19] & 0x0f) as usize;
    (u32::from_be_bytes([h[o], h[o + 1], h[o + 2], h[o + 3]]) & 0x7fff_ffff) % 1_000_000
}

/// The time step a 6-digit `code` matches, one step either side of `now` to allow for clock drift.
/// A step at or before `last_used` is refused, so a code cannot be used twice.
pub fn totp_check(secret_b32: &str, code: &str, now: i64, last_used: i64) -> Option<i64> {
    let secret = decode_secret(secret_b32)?;
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code: u32 = code.parse().ok()?;
    let step = now.div_euclid(TOTP_STEP);
    (step - 1..=step + 1).filter(|s| *s > last_used).find(|s| totp_at(&secret, *s) == code)
}

/// The code an authenticator shows at `now`, for tests.
#[cfg(test)]
pub fn totp_code(secret_b32: &str, now: i64) -> String {
    format!("{:06}", totp_at(&decode_secret(secret_b32).unwrap(), now.div_euclid(TOTP_STEP)))
}

/// The `otpauth://` link an authenticator app reads from the QR code.
pub fn otpauth_uri(secret_b32: &str, username: &str) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    let label = utf8_percent_encode(&format!("Anteria:{username}"), NON_ALPHANUMERIC).to_string();
    format!("otpauth://totp/{label}?secret={secret_b32}&issuer=Anteria&algorithm=SHA1&digits=6&period=30")
}

/// The link as an SVG QR code, dark on light so every camera reads it.
pub fn qr_svg(data: &str) -> String {
    match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(200, 200)
            .dark_color(qrcode::render::svg::Color("#000000"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
        Err(_) => String::new(),
    }
}

/// Encrypt a TOTP secret for storage in the `users` table.
pub fn seal_totp(cipher: &Cipher, secret_b32: &str) -> Result<String> {
    cipher.seal(MFA_SECRET, secret_b32.as_bytes())
}

/// Decrypt a TOTP secret sealed by [`seal_totp`].
pub fn open_totp(cipher: &Cipher, sealed: &str) -> Result<String> {
    String::from_utf8(cipher.open(MFA_SECRET, sealed)?)
        .context("stored two-factor secret is malformed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_vectors() {
        // RFC 6238 appendix B, SHA-1 secret "12345678901234567890", last 6 digits.
        let secret = b"12345678901234567890";
        for (t, code) in [
            (59, 287082),
            (1111111109, 81804),
            (1111111111, 50471),
            (1234567890, 5924),
            (2000000000, 279037),
        ] {
            assert_eq!(totp_at(secret, t / 30), code, "t={t}");
        }
        let b32 = data_encoding::BASE32_NOPAD.encode(secret);
        assert_eq!(totp_check(&b32, "287082", 59, 0), Some(1));
        assert_eq!(totp_check(&b32, "287 082", 59 + 30, 0), Some(1), "one step late is fine");
        assert_eq!(totp_check(&b32, "287082", 59 + 90, 0), None, "three steps late is not");
        assert_eq!(totp_check(&b32, "287082", 59, 1), None, "used already");
        assert_eq!(totp_check(&b32, "28708", 59, 0), None);
        assert_eq!(
            totp_check(&b32.to_lowercase(), "287082", 59, 0),
            Some(1),
            "case does not matter"
        );
    }

    #[test]
    fn secrets_and_links() {
        let s = new_totp_secret();
        assert_eq!(s.len(), 32);
        assert!(decode_secret(&s).is_some());
        let uri = otpauth_uri(&s, "ad min");
        assert!(uri.starts_with("otpauth://totp/Anteria%3Aad%20min?secret="), "{uri}");
        assert!(qr_svg(&uri).contains("<svg"));
        let c = Cipher::from_bytes([1u8; 32]);
        assert_eq!(open_totp(&c, &seal_totp(&c, &s).unwrap()).unwrap(), s);
    }

    #[tokio::test]
    async fn configured_password_replaces_the_stored_one_and_turns_mfa_off() {
        let db = Db::open(":memory:").unwrap();
        assert_eq!(apply_config(&db, None, "first password!").await.unwrap(), Applied::Set);
        let a = db.sign_in_by_name("admin".into()).await.unwrap().unwrap();
        let h = a.password_hash.clone().unwrap();
        assert!(
            a.is_admin && verify_password(&h, "first password!") && !verify_password(&h, "nope")
        );
        assert_eq!(apply_config(&db, None, "first password!").await.unwrap(), Applied::Unchanged);

        db.set_mfa(a.id, Some("sealed".into())).await.unwrap();
        assert_eq!(apply_config(&db, None, "second password").await.unwrap(), Applied::SetMfaOff);
        let a = db.sign_in_by_name("admin".into()).await.unwrap().unwrap();
        assert!(
            a.mfa.is_none()
                && verify_password(a.password_hash.as_deref().unwrap(), "second password")
        );
        // Another name: a second admin account.
        assert_eq!(apply_config(&db, Some("root"), "third password!").await.unwrap(), Applied::Set);
        assert_eq!(db.admin_count().await.unwrap(), 2);
    }

    #[test]
    fn rules() {
        assert!(check_password("123456789012").is_ok() && check_password("éééééé").is_err());
        assert!(
            check_username("admin").is_ok()
                && check_username(" ").is_err()
                && check_username("a\nb").is_err()
        );
    }
}
