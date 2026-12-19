//! `tzip keygen` — generate a post-quantum keypair (#234).
//! `tzip keyring import/list` — manage recipient pubkeys in the system
//! keyring so writable PQC mounts (#242) can resolve per-entry
//! recipient fingerprints without per-run `--recipient` files.

use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use std::path::PathBuf;

use crate::pqc::keys::{
    encode_hybrid_priv, encode_hybrid_pub, encode_mldsa_priv, encode_mldsa_pub,
    read_hybrid_pub_file, write_private_key_file, write_public_key_file,
};

/// Which kind of keypair to generate. Exactly one of `--pq-hybrid`
/// / `--sign ml-dsa` is required; clap enforces the ArgGroup.
#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub enum SignAlgo {
    /// ML-DSA-65 (FIPS 204). The only signing algorithm shipped in
    /// v1 of #234; `slh-dsa` (FIPS 205) is a feature-gated follow-up.
    MlDsa,
}

#[derive(Args, Debug)]
#[command(group = clap::ArgGroup::new("kind").required(true).args(["pq_hybrid", "sign"]))]
pub struct KeygenArgs {
    /// Generate a hybrid (ML-KEM-768 + X25519) recipient keypair.
    /// Write the public key to the first positional arg and the
    /// private key to the second.
    #[arg(long, group = "kind")]
    pub pq_hybrid: bool,

    /// Generate an archive-signing keypair with this algorithm.
    #[arg(long, value_enum, value_name = "ALGO", group = "kind")]
    pub sign: Option<SignAlgo>,

    /// Path for the public-key file.
    pub public_key_path: PathBuf,

    /// Path for the private-key file. Written mode 0600 on Unix.
    pub private_key_path: PathBuf,

    #[arg(short = 'q', long)]
    pub quiet: bool,
}

pub fn run(args: KeygenArgs) -> Result<()> {
    if args.pq_hybrid {
        let (id, pk) = crate::pqc::kem::generate_hybrid_keypair();
        write_public_key_file(&args.public_key_path, &encode_hybrid_pub(&pk))?;
        write_private_key_file(&args.private_key_path, &encode_hybrid_priv(&id))?;
        if !args.quiet {
            eprintln!(
                "tzip keygen: hybrid (ML-KEM-768 + X25519)\n\
                 public key:  {}\n\
                 private key: {} (mode 0600)",
                args.public_key_path.display(),
                args.private_key_path.display(),
            );
        }
        Ok(())
    } else if let Some(algo) = args.sign {
        match algo {
            SignAlgo::MlDsa => {
                let (id, vk) = crate::pqc::sig::generate_signing_keypair();
                write_public_key_file(&args.public_key_path, &encode_mldsa_pub(&vk))?;
                write_private_key_file(&args.private_key_path, &encode_mldsa_priv(&id))?;
                if !args.quiet {
                    eprintln!(
                        "tzip keygen: ML-DSA-65\n\
                         public key:  {}\n\
                         private key: {} (mode 0600)",
                        args.public_key_path.display(),
                        args.private_key_path.display(),
                    );
                }
                Ok(())
            }
        }
    } else {
        bail!("tzip keygen: --pq-hybrid or --sign ml-dsa required")
    }
}

// ───────────────────────────────────────────────────────────────────
// #242: `tzip keyring import` + `tzip keyring list`
// Separate subcommand tree so the UX lives next to `keygen` without
// diluting its surface. Minimal — enough to let writable PQC mounts
// resolve recipient pubkeys from stored fingerprints.
// ───────────────────────────────────────────────────────────────────

#[derive(Args, Debug)]
pub struct KeyringArgs {
    #[command(subcommand)]
    pub action: KeyringAction,
}

#[derive(clap::Subcommand, Debug)]
pub enum KeyringAction {
    /// Store a hybrid recipient public key in the system keyring.
    /// Account name is the pubkey's 16-byte SHA-256-truncated
    /// fingerprint (hex). Writable PQC mounts look pubkeys up by
    /// fingerprint to re-wrap dirty entries for their original
    /// recipient set (#242).
    Import {
        /// PEM-encoded hybrid recipient public key file.
        pub_key: PathBuf,
        #[arg(short = 'q', long)]
        quiet: bool,
    },
    /// List the fingerprint hex of a given pubkey AND print whether
    /// it's currently in the system keyring. Minimal — tzip does not
    /// enumerate keyring contents (`keyring` crate 3.x doesn't
    /// expose cross-platform list); this is a "is this one there?"
    /// probe for scripting.
    List {
        /// One or more PEM-encoded hybrid recipient public key files
        /// to check. For each: prints `<fingerprint-hex> <path>
        /// [stored|absent]`.
        pub_keys: Vec<PathBuf>,
    },
}

pub fn run_keyring(args: KeyringArgs) -> Result<()> {
    match args.action {
        KeyringAction::Import { pub_key, quiet } => {
            let pk = read_hybrid_pub_file(&pub_key)
                .with_context(|| format!("load pubkey {}", pub_key.display()))?;
            let fp = crate::mount::pqc_keyring::keyring_import(&pk)?;
            if !quiet {
                eprintln!(
                    "tzip keyring: imported {} ({})",
                    crate::mount::pqc_keyring::fingerprint_hex(&fp),
                    pub_key.display(),
                );
            }
            Ok(())
        }
        KeyringAction::List { pub_keys } => {
            if pub_keys.is_empty() {
                bail!("tzip keyring list: supply at least one pubkey PEM file");
            }
            for p in &pub_keys {
                let pk = read_hybrid_pub_file(p)
                    .with_context(|| format!("load pubkey {}", p.display()))?;
                let fp = pk.fingerprint();
                let stored =
                    crate::mount::pqc_keyring::keyring_lookup_one(&fp).is_some();
                println!(
                    "{} {} {}",
                    crate::mount::pqc_keyring::fingerprint_hex(&fp),
                    p.display(),
                    if stored { "stored" } else { "absent" },
                );
            }
            Ok(())
        }
    }
}
