//! `tzip keygen` — generate a post-quantum keypair (#234).

use anyhow::{bail, Result};
use clap::{Args, ValueEnum};
use std::path::PathBuf;

use crate::pqc::keys::{
    encode_hybrid_priv, encode_hybrid_pub, encode_mldsa_priv, encode_mldsa_pub,
    write_private_key_file, write_public_key_file,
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
