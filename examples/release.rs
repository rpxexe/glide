//! Signs a release so that installed copies accept it as an update.
//!
//!     cargo run --example release -- keygen <private key file>
//!     cargo run --example release -- sign <private key file> <glide.exe>
//!
//! `keygen` writes the matching `update.pub`, which is built into the program. Keep the private key
//! out of the project: whoever has it can update every copy of Glide.

#[path = "../src/signing.rs"]
mod signing;

use ed25519_dalek::SigningKey;
use std::error::Error;
use std::io::Write;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["keygen", file] => {
            let mut secret = [0u8; 32];
            getrandom::getrandom(&mut secret)?;
            // Never replaces a key: copies built with the old one could not be updated any more.
            std::fs::OpenOptions::new().write(true).create_new(true).open(file)?.write_all(signing::hex(&secret).as_bytes())?;
            std::fs::write("update.pub", signing::hex(SigningKey::from_bytes(&secret).verifying_key().as_bytes()))?;
        }
        ["sign", file, program] => {
            let key = SigningKey::from_bytes(&signing::unhex(&std::fs::read_to_string(file)?).ok_or("not a private key file")?);
            let data = std::fs::read(program)?;
            let signature = signing::sign(&data, env!("CARGO_PKG_VERSION"), &key);
            // Catches a program built with another public key before anyone installs it.
            let public = std::fs::read_to_string("update.pub")?;
            signing::check(&data, signature.as_bytes(), &public)?;
            std::fs::write(std::path::Path::new(program).with_file_name("glide.sig"), signature)?;
            println!("signed version {}", env!("CARGO_PKG_VERSION"));
        }
        _ => return Err("use: keygen <private key file> | sign <private key file> <glide.exe>".into()),
    }
    Ok(())
}
