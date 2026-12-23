//! Encryption of secrets stored in the database (the OPS consumer key and secret, API keys, the
//! admin's two-factor secret).
//!
//! Values are sealed with AES-256-GCM using a random 96-bit nonce per value, and the setting
//! name as associated data, so a ciphertext cannot be moved to another setting. The 256-bit
//! master key is kept in one of two ways:
//!
//! - in the configuration: `ANTERIA_MASTER_KEY` (base64) or a key file, created with 0600
//!   permissions on first start;
//! - in the database, sealed with a key derived from a passphrase (Argon2id, see [`WrappedKey`]).
//!   The server then starts locked, until the admin enters the passphrase in the browser.
//!
//! Without the master key the stored values cannot be read.

use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{AeadCore, Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;

/// Prefix of every sealed value, so that a later format can be told apart.
const VERSION: &str = "v1";

/// The master key, ready to seal and open values. Cloning it copies the key.
#[derive(Clone)]
pub struct Cipher {
    /// AES-256-GCM set up with [`Cipher::key`].
    aead: Aes256Gcm,
    /// The raw key, kept to write the key file, wrap it and compute its fingerprint.
    key: [u8; 32],
}

/// Where the master key was loaded from, for the startup log and the settings page.
#[derive(Clone, Debug)]
pub enum KeySource {
    /// From `ANTERIA_MASTER_KEY`.
    Env,
    /// From an existing key file, at this path.
    File(String),
    /// Generated at this start and written to a new key file, at this path.
    Generated(String),
    /// Stored in the database, sealed with the admin's passphrase.
    Passphrase,
}

/// The 32 key bytes from their base64 text.
fn decode_key(b64: &str) -> Result<[u8; 32]> {
    let raw = B64.decode(b64.trim()).context("master key is not valid base64")?;
    raw.try_into().map_err(|_| anyhow!("master key must be exactly 32 bytes (base64-encoded)"))
}

impl Cipher {
    /// A cipher using `key` as the master key.
    pub fn from_bytes(key: [u8; 32]) -> Self {
        Self { aead: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key)), key }
    }

    /// A new random master key.
    pub fn generate() -> Self {
        Self::from_bytes(Aes256Gcm::generate_key(OsRng).into())
    }

    /// A short fingerprint of the key, to tell whether two copies of it are the same key. It is
    /// a hash of the key: it does not help to guess a 256-bit random key.
    pub fn key_id(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"anteria master key id\0");
        h.update(self.key);
        hex::encode(&h.finalize()[..8])
    }

    /// The master key from the environment value if given, else from `key_file` if it exists.
    pub fn load_configured(
        env_key: Option<&str>,
        key_file: &str,
    ) -> Result<Option<(Self, KeySource)>> {
        if let Some(k) = env_key {
            return Ok(Some((
                Self::from_bytes(decode_key(k).context("ANTERIA_MASTER_KEY")?),
                KeySource::Env,
            )));
        }
        let path = Path::new(key_file);
        if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading key file {key_file}"))?;
            let key = decode_key(&text).with_context(|| format!("key file {key_file}"))?;
            return Ok(Some((Self::from_bytes(key), KeySource::File(key_file.to_string()))));
        }
        Ok(None)
    }

    /// Load the master key from the environment value if given, else from `key_file`,
    /// generating the file if it does not exist yet.
    pub fn load(env_key: Option<&str>, key_file: &str) -> Result<(Self, KeySource)> {
        if let Some(found) = Self::load_configured(env_key, key_file)? {
            return Ok(found);
        }
        let c = Self::generate();
        c.write_key_file(key_file)?;
        Ok((c, KeySource::Generated(key_file.to_string())))
    }

    /// Write the key to a new file readable by its owner only; an existing file is never replaced.
    pub fn write_key_file(&self, key_file: &str) -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(Path::new(key_file))
            .with_context(|| format!("creating key file {key_file}"))?;
        f.write_all(B64.encode(self.key).as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        Ok(())
    }

    /// Encrypt `plaintext`, bound to the setting `name`. Output: `v1:<base64 nonce||ciphertext>`.
    pub fn seal(&self, name: &str, plaintext: &[u8]) -> Result<String> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ct = self
            .aead
            .encrypt(&nonce, Payload { msg: plaintext, aad: name.as_bytes() })
            .map_err(|_| anyhow!("encryption failed"))?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        Ok(format!("{VERSION}:{}", B64.encode(out)))
    }

    /// Decrypt a value sealed by [`Cipher::seal`] for the same setting `name`. Fails with the wrong
    /// key, a value moved from another setting, or a damaged value (GCM checks all three).
    pub fn open(&self, name: &str, sealed: &str) -> Result<Vec<u8>> {
        let Some(body) = sealed.strip_prefix("v1:") else { bail!("unknown encryption format") };
        let raw = B64.decode(body).context("stored value is not valid base64")?;
        if raw.len() < 12 + 16 {
            bail!("stored value is too short");
        }
        let (nonce, ct) = raw.split_at(12);
        self.aead
            .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: name.as_bytes() })
            .map_err(|_| anyhow!("cannot decrypt '{name}': wrong master key or corrupted value"))
    }
}

// ----- master key sealed with a passphrase ----------------------------------------

/// Setting holding the [`WrappedKey`], when the master key is kept in the database.
pub const WRAPPED_KEY: &str = "master_key_wrapped";

/// Same rule as the admin password: at least 12 characters.
pub fn check_passphrase(p: &str) -> Result<()> {
    if p.chars().count() < 12 {
        bail!("the passphrase must be at least 12 characters");
    }
    Ok(())
}

/// The master key sealed with a key derived from a passphrase by Argon2id. The Argon2 settings
/// are stored with it, so that they can be raised later without breaking existing copies.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WrappedKey {
    /// Argon2id memory in KiB, passes and lanes.
    m_kib: u32,
    /// See `m_kib`.
    t: u32,
    /// See `m_kib`.
    p: u32,
    /// Base64 salt.
    salt: String,
    /// The master key, sealed as [`Cipher::seal`] does with the setting name as associated data.
    sealed: String,
    /// [`Cipher::key_id`] of the master key, to check a configured key against it.
    pub key_id: String,
}

/// 64 MiB, 3 passes: about half a second on a small server, once per start.
const KDF: (u32, u32, u32) = (64 * 1024, 3, 1);

/// The key-encryption key derived from `passphrase` and `salt` with Argon2id settings `(m, t, p)`.
fn derive(passphrase: &str, salt: &[u8], (m, t, p): (u32, u32, u32)) -> Result<Cipher> {
    let params =
        argon2::Params::new(m, t, p, Some(32)).map_err(|e| anyhow!("argon2 settings: {e}"))?;
    let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = [0u8; 32];
    a.hash_password_into(passphrase.as_bytes(), salt, &mut out)
        .map_err(|e| anyhow!("argon2: {e}"))?;
    Ok(Cipher::from_bytes(out))
}

impl WrappedKey {
    /// Seal `key` with `passphrase` (at least 12 characters), with a fresh salt and the current
    /// Argon2 settings.
    pub fn wrap(key: &Cipher, passphrase: &str) -> Result<Self> {
        Self::wrap_with(key, passphrase, KDF)
    }

    /// [`WrappedKey::wrap`] with chosen Argon2 settings (tests use cheap ones).
    fn wrap_with(key: &Cipher, passphrase: &str, kdf: (u32, u32, u32)) -> Result<Self> {
        check_passphrase(passphrase)?;
        let mut salt = [0u8; 16];
        rand::Rng::fill(&mut rand::thread_rng(), &mut salt);
        let kek = derive(passphrase, &salt, kdf)?;
        Ok(Self {
            m_kib: kdf.0,
            t: kdf.1,
            p: kdf.2,
            salt: B64.encode(salt),
            sealed: kek.seal(WRAPPED_KEY, &key.key)?,
            key_id: key.key_id(),
        })
    }

    /// The master key, or an error when the passphrase is wrong.
    pub fn unwrap(&self, passphrase: &str) -> Result<Cipher> {
        let salt = B64.decode(&self.salt).context("stored salt is not valid base64")?;
        let kek = derive(passphrase, &salt, (self.m_kib, self.t, self.p))?;
        let raw = kek.open(WRAPPED_KEY, &self.sealed).map_err(|_| anyhow!("wrong passphrase"))?;
        let key: [u8; 32] =
            raw.try_into().map_err(|_| anyhow!("stored master key has the wrong length"))?;
        let c = Cipher::from_bytes(key);
        if c.key_id() != self.key_id {
            bail!("stored master key does not match its fingerprint");
        }
        Ok(c)
    }
}

/// The passphrase-sealed master key stored in the database, if the key is kept there.
pub async fn load_wrapped_key(db: &crate::db::Db) -> Result<Option<WrappedKey>> {
    let Some((v, _)) = db.get_setting(WRAPPED_KEY).await? else { return Ok(None) };
    Ok(Some(
        serde_json::from_str(&v).context("stored passphrase-protected master key is malformed")?,
    ))
}

/// Store the passphrase-sealed master key in the database.
pub async fn save_wrapped_key(db: &crate::db::Db, w: &WrappedKey) -> Result<()> {
    db.set_setting(WRAPPED_KEY, serde_json::to_string(w)?).await
}

/// Store `w` and make sure `passphrase` gets `key` back from what the database now holds, so that
/// the key's other copy can be deleted. Checked once before storing too: an earlier sealed copy is
/// replaced only by one that works.
pub async fn save_wrapped_key_checked(
    db: &crate::db::Db,
    w: WrappedKey,
    key: &Cipher,
    passphrase: String,
) -> Result<()> {
    let id = key.key_id();
    let opens = |w: WrappedKey, passphrase: String, id: String| async move {
        let c = tokio::task::spawn_blocking(move || w.unwrap(&passphrase)).await??;
        if c.key_id() != id {
            bail!("the sealed copy holds another master key");
        }
        anyhow::Ok(())
    };
    opens(w.clone(), passphrase.clone(), id.clone()).await.context("checking the sealed copy")?;
    save_wrapped_key(db, &w).await?;
    let stored = load_wrapped_key(db).await?.context("the sealed master key was not stored")?;
    opens(stored, passphrase, id).await.context("reading the sealed copy back")
}

/// Whether an API key, consumer key or secret looks like one: printable ASCII without spaces, at
/// most 256 characters.
pub fn valid_credential(v: &str) -> bool {
    !v.is_empty() && v.len() <= 256 && v.chars().all(|c| c.is_ascii_graphic())
}

// ----- OPS credentials --------------------------------------------------------

/// Setting holding the OPS consumer key and secret, sealed, as JSON `crate::ops::Credentials`.
pub const OPS_CREDENTIALS: &str = "ops_credentials";

/// Read and decrypt the stored OPS credentials. Returns the credentials and when they were saved.
pub async fn load_ops_credentials(
    db: &crate::db::Db,
    cipher: &Cipher,
) -> Result<Option<(crate::ops::Credentials, i64)>> {
    let Some((sealed, updated_at)) = db.get_setting(OPS_CREDENTIALS).await? else {
        return Ok(None);
    };
    let plain = cipher.open(OPS_CREDENTIALS, &sealed)?;
    let creds = serde_json::from_slice(&plain).context("stored OPS credentials are malformed")?;
    Ok(Some((creds, updated_at)))
}

/// Seal and store the OPS credentials.
pub async fn save_ops_credentials(
    db: &crate::db::Db,
    cipher: &Cipher,
    creds: &crate::ops::Credentials,
) -> Result<()> {
    let plain = serde_json::to_vec(creds)?;
    db.set_setting(OPS_CREDENTIALS, cipher.seal(OPS_CREDENTIALS, &plain)?).await
}

// ----- service API keys ----------------------------------------------------------------

/// Read and decrypt a stored service API key, with when it was saved.
pub async fn load_api_key(
    db: &crate::db::Db,
    cipher: &Cipher,
    p: crate::sources::Provider,
) -> Result<Option<(String, i64)>> {
    let name = p.setting();
    let Some((sealed, updated_at)) = db.get_setting(name).await? else {
        return Ok(None);
    };
    let plain = cipher.open(name, &sealed)?;
    Ok(Some((
        String::from_utf8(plain)
            .with_context(|| format!("stored {} key is malformed", p.label()))?,
        updated_at,
    )))
}

/// Seal and store a service's API key.
pub async fn save_api_key(
    db: &crate::db::Db,
    cipher: &Cipher,
    p: crate::sources::Provider,
    key: &str,
) -> Result<()> {
    let name = p.setting();
    db.set_setting(name, cipher.seal(name, key.as_bytes())?).await
}

/// The SHA-256 of `s`, in hex: how token keys and setup links are stored.
pub fn sha256_hex(s: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(s.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tamper_detection() {
        let c = Cipher::from_bytes([7u8; 32]);
        let sealed = c.seal("ops_credentials", b"hello").unwrap();
        assert!(sealed.starts_with("v1:"));
        assert!(!sealed.contains("hello"));
        assert_ne!(sealed, c.seal("ops_credentials", b"hello").unwrap(), "nonce must be random");
        assert_eq!(c.open("ops_credentials", &sealed).unwrap(), b"hello");

        assert!(c.open("other_setting", &sealed).is_err(), "bound to the setting name");
        assert!(
            Cipher::from_bytes([8u8; 32]).open("ops_credentials", &sealed).is_err(),
            "wrong key"
        );
        let mut raw = B64.decode(&sealed[3..]).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        assert!(c.open("ops_credentials", &format!("v1:{}", B64.encode(raw))).is_err(), "tampered");
    }

    #[test]
    fn key_file_is_generated_then_reused() {
        let dir = std::env::temp_dir().join(format!("anteria-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("k.key");
        let _ = std::fs::remove_file(&file);
        let file = file.to_str().unwrap();

        let (c1, src) = Cipher::load(None, file).unwrap();
        assert!(matches!(src, KeySource::Generated(_)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let sealed = c1.seal("x", b"secret").unwrap();
        let (c2, src) = Cipher::load(None, file).unwrap();
        assert!(matches!(src, KeySource::File(_)));
        assert_eq!(c2.open("x", &sealed).unwrap(), b"secret");

        let env = B64.encode([1u8; 32]);
        assert!(matches!(Cipher::load(Some(&env), file).unwrap().1, KeySource::Env));
        assert!(Cipher::load(Some("short"), file).is_err());

        // A damaged key file stops startup and is left as it is (README, "master key").
        std::fs::write(file, "not a key\n").unwrap();
        assert!(Cipher::load(None, file).is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "not a key\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn passphrase_wraps_the_key() {
        let key = Cipher::from_bytes([5u8; 32]);
        let small = (256, 1, 1);
        let w = WrappedKey::wrap_with(&key, "a long enough passphrase", small).unwrap();
        assert_eq!(w.key_id, key.key_id());
        assert!(!w.sealed.contains(&B64.encode([5u8; 32])));
        let back = w.unwrap("a long enough passphrase").unwrap();
        assert_eq!(back.key_id(), key.key_id());
        let e = w.unwrap("another passphrase!").err().unwrap().to_string();
        assert_eq!(e, "wrong passphrase");
        assert!(WrappedKey::wrap_with(&key, "short", small).is_err(), "12 characters at least");
        // Stored and read back as JSON, with its settings.
        let json = serde_json::to_string(&w).unwrap();
        let w2: WrappedKey = serde_json::from_str(&json).unwrap();
        assert_eq!(w2.unwrap("a long enough passphrase").unwrap().key_id(), key.key_id());
        assert_ne!(Cipher::from_bytes([6u8; 32]).key_id(), key.key_id());
    }

    #[tokio::test]
    async fn credentials_are_stored_encrypted() {
        let db = crate::db::Db::open(":memory:").unwrap();
        let c = Cipher::from_bytes([3u8; 32]);
        assert!(load_ops_credentials(&db, &c).await.unwrap().is_none());
        let creds = crate::ops::Credentials {
            consumer_key: "my-key".into(),
            consumer_secret: "my-secret".into(),
        };
        save_ops_credentials(&db, &c, &creds).await.unwrap();

        let (raw, _) = db.get_setting(OPS_CREDENTIALS).await.unwrap().unwrap();
        assert!(!raw.contains("my-key") && !raw.contains("my-secret"));

        let (back, _) = load_ops_credentials(&db, &c).await.unwrap().unwrap();
        assert_eq!(
            (back.consumer_key.as_str(), back.consumer_secret.as_str()),
            ("my-key", "my-secret")
        );
        assert!(load_ops_credentials(&db, &Cipher::from_bytes([4u8; 32])).await.is_err());
    }

    #[tokio::test]
    async fn a_sealed_copy_that_does_not_open_replaces_nothing() {
        let db = crate::db::Db::open_in_memory().unwrap();
        let (key, other) = (Cipher::generate(), Cipher::generate());
        let pp = "a long passphrase";
        let cheap = (8, 1, 1);
        let good = WrappedKey::wrap_with(&key, pp, cheap).unwrap();
        save_wrapped_key_checked(&db, good.clone(), &key, pp.into()).await.unwrap();
        // One that holds another key, or that the passphrase does not open.
        let wrong = WrappedKey::wrap_with(&other, pp, cheap).unwrap();
        assert!(save_wrapped_key_checked(&db, wrong, &key, pp.into()).await.is_err());
        let wrong = WrappedKey::wrap_with(&key, "another passphrase", cheap).unwrap();
        assert!(save_wrapped_key_checked(&db, wrong, &key, pp.into()).await.is_err());
        let kept = load_wrapped_key(&db).await.unwrap().unwrap();
        assert_eq!(kept.unwrap(pp).unwrap().key_id(), key.key_id());
    }
}
