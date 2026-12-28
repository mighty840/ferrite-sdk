use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use clap::Subcommand;
use ed25519_compact::{KeyPair, Seed};
use ferrite_sdk::ota_manifest::{
    key_id, signing_message, Manifest, SignedManifest, BODY_LEN, SIGNATURE_LEN, SIGNING_CONTEXT,
    VERSION_LEN,
};
use sha2::{Digest, Sha256};

use crate::api::ApiClient;
use crate::output::{print_items, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum OtaCommand {
    /// Deploy an OTA target for a device
    Deploy {
        /// Device ID string
        device_id: String,
        /// Target firmware version
        #[arg(long)]
        version: String,
        /// Target build ID
        #[arg(long, default_value = "0")]
        build_id: i64,
        /// Optional firmware download URL
        #[arg(long)]
        firmware_url: Option<String>,
    },
    /// Show OTA target status for a device
    Status {
        /// Device ID string
        device_id: String,
    },
    /// List all OTA targets
    List,
    /// Cancel (remove) OTA target for a device
    Cancel {
        /// Device ID string
        device_id: String,
    },
    /// Generate an Ed25519 signing key pair (offline)
    Keygen {
        /// Secret key file to create; the public key goes to `<out>.pub`
        #[arg(long)]
        out: PathBuf,
    },
    /// Sign a firmware image, writing its manifest (offline)
    Sign {
        /// Secret key file from `ferrite ota keygen`
        #[arg(long)]
        key: PathBuf,
        /// Raw firmware image as the bootloader expects it (.bin, not ELF)
        #[arg(long)]
        firmware: PathBuf,
        /// Firmware version string (max 32 bytes)
        #[arg(long)]
        version: String,
        /// Build ID the firmware reports (decimal or 0x-prefixed hex)
        #[arg(long, value_parser = parse_u64)]
        build_id: u64,
        /// Anti-rollback counter; devices reject manifests below their minimum
        #[arg(long, default_value = "0")]
        security_version: u32,
        /// Manifest output path (default: `<firmware>.manifest`)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write the message to sign with a key held elsewhere, such as a hardware token (offline)
    Prepare {
        /// Public key of the signer: hex, or a hex, PEM or DER file
        #[arg(long)]
        pubkey: String,
        /// Raw firmware image as the bootloader expects it (.bin, not ELF)
        #[arg(long)]
        firmware: PathBuf,
        /// Firmware version string (max 32 bytes)
        #[arg(long)]
        version: String,
        /// Build ID the firmware reports (decimal or 0x-prefixed hex)
        #[arg(long, value_parser = parse_u64)]
        build_id: u64,
        /// Anti-rollback counter; devices reject manifests below their minimum
        #[arg(long, default_value = "0")]
        security_version: u32,
        /// Output path of the message (default: `<firmware>.tosign`)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Turn a prepared message and its signature into a manifest (offline)
    Attach {
        /// Raw 64-byte Ed25519 signature of the prepared message
        #[arg(long)]
        signature: PathBuf,
        /// Public key of the signer: hex, or a hex, PEM or DER file
        #[arg(long)]
        pubkey: String,
        /// Firmware image the message was prepared for
        #[arg(long)]
        firmware: PathBuf,
        /// Message from `ferrite ota prepare` (default: `<firmware>.tosign`)
        #[arg(long)]
        message: Option<PathBuf>,
        /// Manifest output path (default: `<firmware>.manifest`)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Check a manifest and image against a public key (offline)
    Verify {
        /// Manifest file from `ferrite ota sign`
        #[arg(long)]
        manifest: PathBuf,
        /// Firmware image the manifest describes
        #[arg(long)]
        firmware: PathBuf,
        /// Public key: hex, or a hex (`.pub`), PEM or DER file
        #[arg(long)]
        pubkey: String,
    },
    /// Upload a firmware image (with its manifest) to the server
    Upload {
        /// Firmware image
        #[arg(long)]
        firmware: PathBuf,
        /// Manifest file (default: `<firmware>.manifest` if it exists)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Version, only for unsigned uploads
        #[arg(long)]
        version: Option<String>,
        /// Build ID, only for unsigned uploads
        #[arg(long, value_parser = parse_u64)]
        build_id: Option<u64>,
    },
}

pub fn run(cmd: &OtaCommand, client: &ApiClient, format: OutputFormat) -> Result<()> {
    match cmd {
        OtaCommand::Deploy {
            device_id,
            version,
            build_id,
            firmware_url,
        } => {
            let target =
                client.set_ota_target(device_id, version, *build_id, firmware_url.as_deref())?;
            println!("OTA target set for {device_id}: {}", target.target_version);
        }
        OtaCommand::Status { device_id } => {
            let target = client.get_ota_target(device_id)?;
            print_items(&[target], format)?;
        }
        OtaCommand::List => {
            let targets = client.list_ota_targets()?;
            print_items(&targets, format)?;
        }
        OtaCommand::Cancel { device_id } => {
            client.delete_ota_target(device_id)?;
            println!("OTA target cancelled for {device_id}.");
        }
        OtaCommand::Keygen { out } => keygen(out)?,
        OtaCommand::Sign {
            key,
            firmware,
            version,
            build_id,
            security_version,
            out,
        } => {
            let seed = read_seed(key)?;
            let image = read_file(firmware)?;
            let signed = sign_image(&seed, &image, version, *build_id, *security_version)?;
            write_manifest(&signed, firmware, out.as_deref())?;
        }
        OtaCommand::Prepare {
            pubkey,
            firmware,
            version,
            build_id,
            security_version,
            out,
        } => {
            let public_key = read_public_key(pubkey)?;
            let image = read_file(firmware)?;
            let manifest =
                manifest_for(&public_key, &image, version, *build_id, *security_version)?;
            let out = out
                .clone()
                .unwrap_or_else(|| with_suffix(firmware, ".tosign"));
            fs::write(&out, signing_message(&manifest.encode_body()))
                .with_context(|| format!("failed to write {}", out.display()))?;
            println!("Prepared {}", firmware.display());
            print_manifest(&manifest);
            println!("  public key       {}", hex::encode(public_key));
            println!("To sign (Ed25519, not prehashed): {}", out.display());
        }
        OtaCommand::Attach {
            signature,
            pubkey,
            firmware,
            message,
            out,
        } => {
            let message = message
                .clone()
                .unwrap_or_else(|| with_suffix(firmware, ".tosign"));
            let signed = attach_signature(
                &read_file(&message)?,
                &read_file(signature)?,
                &read_file(firmware)?,
                &read_public_key(pubkey)?,
            )?;
            write_manifest(&signed, firmware, out.as_deref())?;
        }
        OtaCommand::Verify {
            manifest,
            firmware,
            pubkey,
        } => {
            let public_key = read_public_key(pubkey)?;
            let signed = SignedManifest::from_bytes(&read_file(manifest)?)
                .map_err(|e| anyhow::anyhow!("invalid manifest: {e:?}"))?;
            verify_image(&signed, &read_file(firmware)?, &public_key)?;
            let m = signed.unverified();
            println!(
                "OK: {} build {} (security_version {}) signed by {}",
                m.version,
                m.build_id,
                m.security_version,
                hex::encode(m.key_id)
            );
        }
        OtaCommand::Upload {
            firmware,
            manifest,
            version,
            build_id,
        } => {
            let image = read_file(firmware)?;
            let manifest = match manifest {
                Some(p) => Some(read_file(p)?),
                None => {
                    let default = manifest_path(firmware);
                    if default.exists() {
                        Some(read_file(&default)?)
                    } else {
                        None
                    }
                }
            };
            let manifest_hex = match &manifest {
                Some(bytes) => {
                    let signed = SignedManifest::from_bytes(bytes)
                        .map_err(|e| anyhow::anyhow!("invalid manifest: {e:?}"))?;
                    Some(String::from_utf8_lossy(&signed.to_hex()).into_owned())
                }
                None => {
                    eprintln!("warning: uploading without a manifest; devices will refuse it");
                    None
                }
            };
            let artifact = client.upload_firmware(
                image,
                manifest_hex.as_deref(),
                version.as_deref(),
                *build_id,
            )?;
            println!(
                "Uploaded firmware #{}: {} build {} (signer: {})",
                artifact["id"],
                artifact["version"].as_str().unwrap_or("?"),
                artifact["build_id"],
                artifact["signer"].as_str().unwrap_or("none"),
            );
        }
    }
    Ok(())
}

fn keygen(out: &Path) -> Result<()> {
    let pub_path = out.with_extension(match out.extension() {
        Some(ext) => format!("{}.pub", ext.to_string_lossy()),
        None => "pub".into(),
    });
    let kp = KeyPair::generate();
    let seed = kp.sk.seed();

    write_new_file(out, format!("{}\n", hex::encode(*seed)).as_bytes(), true)?;
    write_new_file(
        &pub_path,
        format!("{}\n", hex::encode(*kp.pk)).as_bytes(),
        false,
    )?;

    let pk: [u8; 32] = *kp.pk;
    println!("Secret key: {} (keep offline, never commit)", out.display());
    println!("Public key: {}", pub_path.display());
    println!("Key ID:     {}", hex::encode(key_id(&pk)));
    println!();
    println!("Server:   OTA_TRUSTED_KEYS={}", hex::encode(pk));
    println!("Firmware: {}", rust_key_const(&pk));
    Ok(())
}

/// Build and sign a manifest for `image`.
pub fn sign_image(
    seed: &[u8; 32],
    image: &[u8],
    version: &str,
    build_id: u64,
    security_version: u32,
) -> Result<SignedManifest> {
    let kp = KeyPair::from_seed(Seed::new(*seed));
    let body = manifest_for(&kp.pk, image, version, build_id, security_version)?.encode_body();
    let signature = kp.sk.sign(signing_message(&body), None);
    SignedManifest::new(body, *signature).map_err(|e| anyhow::anyhow!("manifest: {e:?}"))
}

/// The manifest for `image`, to be signed with the key of `public_key`.
fn manifest_for(
    public_key: &[u8; 32],
    image: &[u8],
    version: &str,
    build_id: u64,
    security_version: u32,
) -> Result<Manifest> {
    if version.len() > VERSION_LEN {
        bail!("version must be at most {VERSION_LEN} bytes");
    }
    if version.contains('\0') {
        bail!("version must not contain NUL");
    }
    let image_size = u32::try_from(image.len()).context("firmware image larger than 4 GiB")?;
    let mut v = heapless::String::new();
    v.push_str(version)
        .map_err(|_| anyhow::anyhow!("version too long"))?;
    Ok(Manifest {
        build_id,
        security_version,
        image_size,
        sha256: Sha256::digest(image).into(),
        version: v,
        key_id: key_id(public_key),
    })
}

/// Build a manifest from a prepared message and a signature made elsewhere.
/// Fails unless a device that trusts `public_key` would accept both and `image`.
pub fn attach_signature(
    message: &[u8],
    signature: &[u8],
    image: &[u8],
    public_key: &[u8; 32],
) -> Result<SignedManifest> {
    let body = message
        .strip_prefix(SIGNING_CONTEXT)
        .and_then(|body| <[u8; BODY_LEN]>::try_from(body).ok())
        .context("not a message from `ferrite ota prepare`")?;
    let signature = <[u8; SIGNATURE_LEN]>::try_from(signature).map_err(|_| {
        anyhow::anyhow!(
            "the signature must be {SIGNATURE_LEN} raw bytes, not {}",
            signature.len()
        )
    })?;
    let signed =
        SignedManifest::new(body, signature).map_err(|e| anyhow::anyhow!("message: {e:?}"))?;
    verify_image(&signed, image, public_key)?;
    Ok(signed)
}

/// Check signature, size and hash of `image` against `signed`.
pub fn verify_image(signed: &SignedManifest, image: &[u8], public_key: &[u8; 32]) -> Result<()> {
    let manifest = signed
        .verify(&[*public_key])
        .map_err(|e| anyhow::anyhow!("signature check failed: {e:?}"))?;
    let mut verifier = ferrite_sdk::ota_manifest::ImageVerifier::new(manifest);
    verifier
        .update(image)
        .and_then(|_| verifier.finish())
        .map_err(|e| anyhow::anyhow!("image does not match manifest: {e:?}"))
}

fn write_manifest(signed: &SignedManifest, firmware: &Path, out: Option<&Path>) -> Result<()> {
    let out = out.map_or_else(|| manifest_path(firmware), Path::to_path_buf);
    fs::write(&out, signed.to_bytes())
        .with_context(|| format!("failed to write {}", out.display()))?;
    println!("Signed {}", firmware.display());
    print_manifest(signed.unverified());
    println!("Manifest: {}", out.display());
    Ok(())
}

fn print_manifest(m: &Manifest) {
    println!("  version          {}", m.version);
    println!("  build_id         {}", m.build_id);
    println!("  security_version {}", m.security_version);
    println!("  image            {} bytes", m.image_size);
    println!("  sha256           {}", hex::encode(m.sha256));
    println!("  key_id           {}", hex::encode(m.key_id));
}

fn manifest_path(firmware: &Path) -> PathBuf {
    with_suffix(firmware, ".manifest")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("failed to read {}", path.display()))
}

fn read_seed(path: &Path) -> Result<[u8; 32]> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read key {}", path.display()))?;
    parse_hex32(text.trim()).with_context(|| format!("{} is not a ferrite OTA key", path.display()))
}

fn read_public_key(arg: &str) -> Result<[u8; 32]> {
    if let Ok(key) = parse_hex32(arg.trim()) {
        return Ok(key);
    }
    let bytes = fs::read(arg).with_context(|| format!("failed to read public key {arg}"))?;
    parse_public_key(&bytes).with_context(|| format!("{arg} is not an Ed25519 public key"))
}

/// Everything before the key in a DER-encoded Ed25519 public key (RFC 8410).
const ED25519_SPKI: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Reads a public key file: hex as `ferrite ota keygen` writes it, or PEM or DER
/// as OpenSSL and hardware tokens export it.
fn parse_public_key(bytes: &[u8]) -> Result<[u8; 32]> {
    let from_der = |der: &[u8]| {
        der.strip_prefix(&ED25519_SPKI)
            .and_then(|key| <[u8; 32]>::try_from(key).ok())
            .context("a public key, but not for Ed25519")
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return from_der(bytes);
    };
    let pem = text
        .trim()
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|rest| rest.strip_suffix("-----END PUBLIC KEY-----"));
    match pem {
        Some(body) => {
            let body: String = body.split_whitespace().collect();
            from_der(&base64::engine::general_purpose::STANDARD.decode(body)?)
        }
        // DER can happen to be valid UTF-8.
        None => from_der(bytes).or_else(|_| parse_hex32(text.trim())),
    }
}

fn parse_hex32(s: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(s).context("not valid hex")?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| anyhow::anyhow!("expected 32 bytes"))
}

fn parse_u64(s: &str) -> Result<u64, String> {
    let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse(),
    };
    parsed.map_err(|e| format!("invalid number {s:?}: {e}"))
}

fn rust_key_const(pk: &[u8; 32]) -> String {
    let bytes: Vec<String> = pk.iter().map(|b| format!("0x{b:02x}")).collect();
    format!(
        "pub const OTA_TRUSTED_KEYS: [[u8; 32]; 1] = [[{}]];",
        bytes.join(", ")
    )
}

/// Create a file that must not exist yet; secret files are owner-only.
fn write_new_file(path: &Path, contents: &[u8], secret: bool) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if secret { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = secret;
    let mut file = options.open(path).with_context(|| {
        format!(
            "failed to create {} (does it already exist?)",
            path.display()
        )
    })?;
    file.write_all(contents)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [3; 32];

    fn public_key() -> [u8; 32] {
        *KeyPair::from_seed(Seed::new(SEED)).pk
    }

    #[test]
    fn sign_then_verify_roundtrip() {
        let image = vec![0xEE; 1000];
        let signed = sign_image(&SEED, &image, "1.0.0", 0xABCD, 4).unwrap();
        let parsed = SignedManifest::from_bytes(&signed.to_bytes()).unwrap();
        verify_image(&parsed, &image, &public_key()).unwrap();
        assert_eq!(parsed.unverified().security_version, 4);
    }

    #[test]
    fn verify_rejects_other_image_and_key() {
        let image = vec![0xEE; 1000];
        let signed = sign_image(&SEED, &image, "1.0.0", 1, 0).unwrap();
        assert!(verify_image(&signed, &[0xEF; 1000], &public_key()).is_err());
        assert!(verify_image(&signed, &image, &[9; 32]).is_err());
    }

    /// `prepare`, and a signature as an external signer makes it.
    fn prepared(image: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let manifest = manifest_for(&public_key(), image, "1.0.0", 0xABCD, 4).unwrap();
        let message = signing_message(&manifest.encode_body());
        let signature = KeyPair::from_seed(Seed::new(SEED)).sk.sign(message, None);
        (message.to_vec(), signature.to_vec())
    }

    #[test]
    fn attached_signature_gives_the_same_manifest_as_sign() {
        let image = vec![0xEE; 1000];
        let (message, signature) = prepared(&image);
        let attached = attach_signature(&message, &signature, &image, &public_key()).unwrap();
        let signed = sign_image(&SEED, &image, "1.0.0", 0xABCD, 4).unwrap();
        assert_eq!(attached.to_bytes(), signed.to_bytes());
    }

    #[test]
    fn attach_refuses_what_a_device_would_refuse() {
        let image = vec![0xEE; 1000];
        let (message, signature) = prepared(&image);
        let attach =
            |m: &[u8], s: &[u8], i: &[u8], k: &[u8; 32]| attach_signature(m, s, i, k).is_err();
        let other_key = *KeyPair::from_seed(Seed::new([4; 32])).pk;
        assert!(attach(&message, &signature, &[0xEF; 1000], &public_key()));
        assert!(attach(&message, &signature, &image, &other_key));
        for at in 0..message.len() {
            let mut changed = message.clone();
            changed[at] ^= 1;
            assert!(
                attach(&changed, &signature, &image, &public_key()),
                "byte {at}"
            );
        }
        for at in 0..signature.len() {
            let mut changed = signature.clone();
            changed[at] ^= 1;
            assert!(
                attach(&message, &changed, &image, &public_key()),
                "byte {at}"
            );
        }
        let hex = hex::encode(&signature);
        assert!(attach(&message, hex.as_bytes(), &image, &public_key()));
        assert!(attach(&message[1..], &signature, &image, &public_key()));
    }

    #[test]
    fn public_keys_are_read_as_hex_pem_and_der() {
        // The key pair of RFC 8410, section 10.
        let pem = "-----BEGIN PUBLIC KEY-----\n\
                   MCowBQYDK2VwAyEAGb9ECWmEzf6FQbrBZ9w7lshQhqowtrbLDFw4rXAxZuE=\n\
                   -----END PUBLIC KEY-----\n";
        let key = parse_hex32("19bf44096984cdfe8541bac167dc3b96c85086aa30b6b6cb0c5c38ad703166e1")
            .unwrap();
        assert_eq!(parse_public_key(pem.as_bytes()).unwrap(), key);
        assert_eq!(
            parse_public_key(pem.replace('\n', "\r\n").as_bytes()).unwrap(),
            key
        );
        assert_eq!(
            parse_public_key(format!("{}\n", hex::encode(key)).as_bytes()).unwrap(),
            key
        );
        for key in [key, [0x41; 32]] {
            let der = [&ED25519_SPKI[..], &key].concat();
            assert_eq!(parse_public_key(&der).unwrap(), key);
            // X25519 has another algorithm number.
            let mut other = der.clone();
            other[8] = 0x6e;
            assert!(parse_public_key(&other).is_err());
            assert!(parse_public_key(&der[..43]).is_err());
        }
        assert!(parse_public_key(b"").is_err());
        assert!(parse_public_key(&pem.as_bytes()[..60]).is_err());
    }

    #[test]
    fn version_limits() {
        assert!(sign_image(&SEED, b"x", &"v".repeat(33), 1, 0).is_err());
        assert!(sign_image(&SEED, b"x", &"v".repeat(32), 1, 0).is_ok());
        assert!(sign_image(&SEED, b"x", "a\0b", 1, 0).is_err());
    }

    #[test]
    fn build_id_parsing() {
        assert_eq!(parse_u64("42"), Ok(42));
        assert_eq!(parse_u64("0xDEADBEEF"), Ok(0xDEAD_BEEF));
        assert!(parse_u64("nope").is_err());
    }

    #[test]
    fn keygen_writes_owner_only_secret_and_refuses_overwrite() {
        let dir = std::env::temp_dir().join(format!("ferrite-keygen-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let key = dir.join("ota.key");
        keygen(&key).unwrap();

        let seed = read_seed(&key).unwrap();
        let pk = read_public_key(dir.join("ota.key.pub").to_str().unwrap()).unwrap();
        assert_eq!(*KeyPair::from_seed(Seed::new(seed)).pk, pk);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(keygen(&key).is_err(), "must not overwrite an existing key");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_path_appends_suffix() {
        assert_eq!(
            manifest_path(Path::new("out/fw.bin")),
            PathBuf::from("out/fw.bin.manifest")
        );
    }
}
