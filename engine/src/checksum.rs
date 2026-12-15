//! Whole-file checksums (idea from Mister Download Manager; our own code). A finished file is
//! checked against a hash before it takes its name:
//! - one the user gave (Download File Info): the file must match, or the download fails;
//! - one the server announced (`Repr-Digest`, `Digest`, `Content-MD5`, `x-goog-hash`): a
//!   mismatch is only a warning, the file is kept (servers announce what they store, which is
//!   not always what they send).
//!
//! A checksum is kept as `<algorithm>:<hex>`; a server's starts with `server:`.

use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use reqwest::Response;

pub(crate) const SERVER: &str = "server:";

const ALGORITHMS: [(&str, usize); 4] = [("md5", 16), ("sha1", 20), ("sha256", 32), ("sha512", 64)];

/// A checksum typed by the user: `sha256:<hex>`, `SHA-256 <hex>`, or plain hex (the algorithm
/// from its length). Empty input is no checksum.
pub fn parse(text: &str) -> Result<Option<String>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let (named, hex) = match text.rsplit_once([':', ' ', '=']) {
        Some((a, h)) => (Some(a.trim_end_matches([':', ' ', '=']).trim().to_ascii_lowercase().replace('-', "")), h.trim()),
        None => (None, text),
    };
    let hex = hex.to_ascii_lowercase();
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("The checksum must be written in hexadecimal digits".into());
    }
    let by_length = ALGORITHMS.iter().find(|(_, n)| n * 2 == hex.len()).map(|(a, _)| *a);
    let algorithm = match named {
        Some(name) => ALGORITHMS
            .iter()
            .find(|(a, n)| *a == name && n * 2 == hex.len())
            .map(|(a, _)| *a)
            .ok_or_else(|| format!("Not a {name} checksum (MD5, SHA-1, SHA-256 and SHA-512 are supported)"))?,
        None => by_length.ok_or("Unknown checksum: give an MD5, SHA-1, SHA-256 or SHA-512 value")?,
    };
    Ok(Some(format!("{algorithm}:{hex}")))
}

/// The whole file's checksum the server announced, if any (strongest algorithm first).
pub(crate) fn from_response(resp: &Response) -> Option<String> {
    let headers = resp.headers();
    let all = |name: &str| headers.get_all(name).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(",");
    let mut found: Vec<(&str, Vec<u8>)> = Vec::new();
    let b64 = |v: &str| base64::engine::general_purpose::STANDARD.decode(v.trim().trim_matches(':')).ok();
    // RFC 9530 `Repr-Digest: sha-256=:<base64>:`, RFC 3230 `Digest: SHA-256=<base64>`,
    // Google's `x-goog-hash: crc32c=…, md5=…`.
    for value in [all("repr-digest"), all("digest"), all("x-goog-hash")] {
        for item in value.split(',') {
            let Some((name, v)) = item.split_once('=') else { continue };
            let name = name.trim().to_ascii_lowercase().replace('-', "");
            if let (Some((a, n)), Some(bytes)) = (ALGORITHMS.iter().find(|(a, _)| *a == name), b64(v)) {
                if bytes.len() == *n {
                    found.push((a, bytes));
                }
            }
        }
    }
    if let Some(bytes) = headers.get("content-md5").and_then(|v| v.to_str().ok()).and_then(b64).filter(|b| b.len() == 16) {
        found.push(("md5", bytes));
    }
    let strength = |a: &str| ALGORITHMS.iter().position(|(x, _)| *x == a);
    found.into_iter().max_by_key(|(a, _)| strength(a)).map(|(a, b)| format!("{SERVER}{a}:{}", hex(&b)))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hashes the file (read in pieces, never whole) and compares. `Err` says what differs.
pub(crate) fn verify(path: &Path, expected: &str) -> Result<(), String> {
    let spec = expected.strip_prefix(SERVER).unwrap_or(expected);
    let (algorithm, want) = spec.split_once(':').ok_or("Invalid checksum")?;
    let got = hash_file(path, algorithm).map_err(|e| format!("Cannot read the file to check it: {e}"))?;
    if got == want {
        Ok(())
    } else {
        Err(format!("{} checksum does not match (expected {want}, got {got})", algorithm.to_ascii_uppercase()))
    }
}

fn hash_file(path: &Path, algorithm: &str) -> std::io::Result<String> {
    fn run<D: sha2::Digest>(mut file: std::fs::File) -> std::io::Result<String> {
        let mut hasher = D::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                return Ok(hex(&hasher.finalize()));
            }
            hasher.update(&buf[..n]);
        }
    }
    let file = std::fs::File::open(path)?;
    match algorithm {
        "md5" => run::<md5::Md5>(file),
        "sha1" => run::<sha1::Sha1>(file),
        "sha256" => run::<sha2::Sha256>(file),
        "sha512" => run::<sha2::Sha512>(file),
        _ => Err(std::io::Error::other(format!("unknown algorithm {algorithm}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn parses_named_and_plain_checksums() {
        assert_eq!(parse(""), Ok(None));
        assert_eq!(parse(ABC_SHA256).unwrap().unwrap(), format!("sha256:{ABC_SHA256}"));
        assert_eq!(parse(&format!("SHA-256: {}", ABC_SHA256.to_uppercase())).unwrap().unwrap(), format!("sha256:{ABC_SHA256}"));
        assert_eq!(parse("md5 900150983cd24fb0d6963f7d28e17f72").unwrap().unwrap(), "md5:900150983cd24fb0d6963f7d28e17f72");
        assert!(parse("md5:abc").is_err());
        assert!(parse("xyz").is_err());
    }

    #[test]
    fn verifies_a_file() {
        let path = std::env::temp_dir().join(format!("downloadmanager-checksum-{}", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(verify(&path, &format!("sha256:{ABC_SHA256}")), Ok(()));
        assert_eq!(verify(&path, "server:md5:900150983cd24fb0d6963f7d28e17f72"), Ok(()));
        assert!(verify(&path, "sha1:0000000000000000000000000000000000000000").unwrap_err().contains("does not match"));
        let _ = std::fs::remove_file(path);
    }
}
