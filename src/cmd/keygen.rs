//! `tzip keygen` — generate a post-quantum keypair (#234).

use anyhow::{bail, Result};

use crate::cli::{KeygenArgs, SignAlgo};
use crate::pqc::keys::{
    encode_hybrid_priv, encode_hybrid_pub, encode_mldsa_priv, encode_mldsa_pub,
    write_private_key_file, write_public_key_file,
};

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
