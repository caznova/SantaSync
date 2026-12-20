use std::{env, fs, io::Write, path::PathBuf};

fn read_secret_input(file_var: &str, inline_var: &str) -> Option<Vec<u8>> {
    println!("cargo:rerun-if-env-changed={file_var}");
    println!("cargo:rerun-if-env-changed={inline_var}");
    if let Ok(path) = env::var(file_var) {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            println!("cargo:rerun-if-changed={trimmed}");
            let bytes = fs::read(trimmed).unwrap_or_else(|e| {
                panic!("failed to read {file_var} at {trimmed}: {e}");
            });
            assert!(!bytes.is_empty(), "{file_var} at {trimmed} is empty");
            return Some(bytes);
        }
    }
    if let Ok(pem) = env::var(inline_var)
        && !pem.trim().is_empty()
    {
        return Some(pem.into_bytes());
    }
    None
}

fn main() {
    println!("cargo:rerun-if-env-changed=SSYNC_PRIVATE_MTLS_HOSTS");
    println!("cargo:rerun-if-env-changed=SSYNC_PRIVATE_DEFAULT_URL");

    let cert = read_secret_input("SSYNC_PRIVATE_MTLS_CERT_FILE", "SSYNC_PRIVATE_MTLS_CERT_PEM");
    let key = read_secret_input("SSYNC_PRIVATE_MTLS_KEY_FILE", "SSYNC_PRIVATE_MTLS_KEY_PEM");
    let ca = read_secret_input("SSYNC_PRIVATE_MTLS_CA_FILE", "SSYNC_PRIVATE_MTLS_CA_PEM");

    match (&cert, &key) {
        (Some(_), None) => panic!(
            "SSYNC_PRIVATE_MTLS_CERT_FILE/_PEM is set without SSYNC_PRIVATE_MTLS_KEY_FILE/_PEM"
        ),
        (None, Some(_)) => panic!(
            "SSYNC_PRIVATE_MTLS_KEY_FILE/_PEM is set without SSYNC_PRIVATE_MTLS_CERT_FILE/_PEM"
        ),
        _ => {}
    }

    let hosts = env::var("SSYNC_PRIVATE_MTLS_HOSTS")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let default_url = env::var("SSYNC_PRIVATE_DEFAULT_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dest = out_dir.join("private_mtls_generated.rs");
    let mut f = fs::File::create(&dest).expect("create private_mtls_generated.rs");

    match cert {
        Some(bytes) => writeln!(f, "pub(crate) const EMBEDDED_CERT_PEM: Option<&[u8]> = Some(&{bytes:?});").unwrap(),
        None => writeln!(f, "pub(crate) const EMBEDDED_CERT_PEM: Option<&[u8]> = None;").unwrap(),
    }
    match key {
        Some(bytes) => writeln!(f, "pub(crate) const EMBEDDED_KEY_PEM: Option<&[u8]> = Some(&{bytes:?});").unwrap(),
        None => writeln!(f, "pub(crate) const EMBEDDED_KEY_PEM: Option<&[u8]> = None;").unwrap(),
    }
    match ca {
        Some(bytes) => writeln!(f, "pub(crate) const EMBEDDED_CA_PEM: Option<&[u8]> = Some(&{bytes:?});").unwrap(),
        None => writeln!(f, "pub(crate) const EMBEDDED_CA_PEM: Option<&[u8]> = None;").unwrap(),
    }
    match hosts {
        Some(h) => writeln!(f, "pub(crate) const EMBEDDED_MTLS_HOSTS: Option<&str> = Some({h:?});").unwrap(),
        None => writeln!(f, "pub(crate) const EMBEDDED_MTLS_HOSTS: Option<&str> = None;").unwrap(),
    }
    match default_url {
        Some(u) => writeln!(f, "pub(crate) const EMBEDDED_DEFAULT_URL: Option<&str> = Some({u:?});").unwrap(),
        None => writeln!(f, "pub(crate) const EMBEDDED_DEFAULT_URL: Option<&str> = None;").unwrap(),
    }
}
