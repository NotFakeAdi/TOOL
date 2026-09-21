//! Secret scanning over tracked files, as a build failure.
//!
//! High-signal patterns only, so a hit means something:
//! - a Solana keypair file's content: a JSON array of exactly 64 integers
//!   in 0..=255;
//! - a PEM private key block;
//! - a filled assignment to a secret-named variable (`*_TOKEN=`,
//!   `*PASSPHRASE=`, …) outside Rust source, where a placeholder (`…`, `...`,
//!   `<…>`, `$VAR`, empty) is fine;
//! - a tracked file whose name marks it as secret material (`*.keystore`,
//!   `.env`, `id*.json` outside the recorded-transaction fixtures).

/// One finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// File.
    pub path: String,
    /// 1-based line.
    pub line: usize,
    /// What matched (never the secret itself).
    pub what: &'static str,
}

fn line_of(text: &str, offset: usize) -> usize {
    text[..offset].bytes().filter(|b| *b == b'\n').count() + 1
}

/// A JSON array of exactly 64 byte values: a Solana CLI keypair.
fn keypair_arrays(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for (start, _) in text.match_indices('[') {
        let Some(len) = text[start..].find(']') else {
            continue;
        };
        if len > 64 * 5 {
            continue;
        }
        let body = &text[start + 1..start + len];
        let items: Vec<&str> = body.split(',').map(str::trim).collect();
        if items.len() == 64
            && items
                .iter()
                .all(|i| !i.is_empty() && i.parse::<u16>().is_ok_and(|v| v <= 255))
        {
            out.push(start);
        }
    }
    out
}

const SECRET_WORDS: [&str; 6] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSPHRASE",
    "PRIVATE_KEY",
    "API_KEY",
];

fn is_placeholder(value: &str) -> bool {
    let v = value.trim().trim_matches(|c| c == '"' || c == '\'');
    v.is_empty()
        || v.starts_with('$')
        || v.starts_with('<')
        || v.starts_with('…')
        || v.starts_with("...")
        || v.contains("replace")
        || v.contains("example")
}

/// Filled `NAME=value` assignments to secret-named variables.
fn filled_assignments(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start().trim_start_matches("export ");
        if let Some((name, value)) = trimmed.split_once('=') {
            let name = name.trim();
            let is_var = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            let value = value.split_whitespace().next().unwrap_or("");
            if is_var && SECRET_WORDS.iter().any(|w| name.contains(w)) && !is_placeholder(value) {
                out.push(offset);
            }
        }
        offset += line.len();
    }
    out
}

/// Scan one file.
#[must_use]
pub fn scan_file(path: &str, text: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    let name = path.rsplit('/').next().unwrap_or(path);
    // Fixtures are public chain data (recorded transactions are named by
    // signature, which can start with "id"); their content is still scanned.
    let in_fixtures = path.starts_with("fixtures/");
    if name.ends_with(".keystore")
        || name == ".env"
        || (name.starts_with("id") && name.ends_with(".json") && !in_fixtures)
    {
        out.push(Finding {
            path: path.into(),
            line: 1,
            what: "tracked file named like secret material",
        });
    }
    for start in keypair_arrays(text) {
        out.push(Finding {
            path: path.into(),
            line: line_of(text, start),
            what: "64-byte JSON array (keypair file format)",
        });
    }
    for (start, _) in text.match_indices("-----BEGIN") {
        let head = &text[start..text.len().min(start + 64)];
        if head.contains("PRIVATE KEY-----") {
            out.push(Finding {
                path: path.into(),
                line: line_of(text, start),
                what: "PEM private key",
            });
        }
    }
    if !path.ends_with(".rs") {
        for start in filled_assignments(text) {
            out.push(Finding {
                path: path.into(),
                line: line_of(text, start),
                what: "filled assignment to a secret-named variable",
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keypair_file_is_found() {
        let bytes: Vec<String> = (0..64).map(|i| (i * 3 % 256).to_string()).collect();
        let text = format!("x\n[{}]\n", bytes.join(","));
        let found = scan_file("wallets/w.json", &text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line, 2);
        // 32 bytes (a pubkey) or 65 values are not keypairs.
        let short: Vec<String> = (0..32).map(|i| i.to_string()).collect();
        assert!(scan_file("a.json", &format!("[{}]", short.join(","))).is_empty());
        let long: Vec<String> = (0..65).map(|i| i.to_string()).collect();
        assert!(scan_file("a.json", &format!("[{}]", long.join(","))).is_empty());
    }

    #[test]
    fn pem_keys_and_filled_secrets_are_found_placeholders_are_not() {
        // Built at run time so this file does not trip its own scan.
        let pem = format!("-----BEGIN OPENSSH {} KEY-----\nabc\n", "PRIVATE");
        assert_eq!(scan_file("k.txt", &pem).len(), 1);
        assert_eq!(scan_file("e.env", "YELLOWSTONE_X_TOKEN=abc123\n").len(), 1);
        assert_eq!(
            scan_file("e.env", "export TOOL_KEYSTORE_PASSPHRASE=hunter2\n").len(),
            1
        );
        for placeholder in [
            "TOOL_KEYSTORE_PASSPHRASE=\n",
            "TOOL_KEYSTORE_PASSPHRASE=… engine keys new\n",
            "YELLOWSTONE_X_TOKEN=$FROM_VAULT\n",
            "API_KEY=<replace me>\n",
        ] {
            assert!(scan_file("d.md", placeholder).is_empty(), "{placeholder}");
        }
        assert!(
            scan_file("src/lib.rs", "const TOKEN=1;").is_empty(),
            "Rust source is covered by review and the signer's own rules"
        );
    }

    #[test]
    fn secret_file_names_are_found_but_fixture_names_are_not() {
        assert_eq!(scan_file("keys/prod.keystore", "").len(), 1);
        assert_eq!(scan_file(".env", "").len(), 1);
        assert_eq!(scan_file("id.json", "").len(), 1);
        assert!(scan_file("fixtures/mainnet/pump/successful/tx/idAbc.json", "{}").is_empty());
    }
}
