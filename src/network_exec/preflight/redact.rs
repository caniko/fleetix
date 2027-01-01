use serde_json::Value;

const MASK: &str = "[REDACTED]";
const LABELS: [&str; 8] = [
    "privatekey",
    "presharedkey",
    "private-key",
    "preshared-key",
    "private_key",
    "preshared_key",
    "private key",
    "preshared key",
];

/// Mask key material, preserving the surrounding diagnostic or evidence frame.
pub fn redact_sensitive_text(input: &str) -> String {
    // Decode escaped strings before matching, and keep non-sensitive JSON
    // byte-for-byte, including its original formatting and key order.
    if input.trim_start().starts_with(['{', '[', '"']) {
        if let Ok(mut json) = serde_json::from_str::<Value>(input) {
            return if redact_json(&mut json) {
                let mut output = json.to_string();
                output.push_str(&input[input.trim_end().len()..]);
                output
            } else {
                input.to_owned()
            };
        }
    }
    redact_plain(input).unwrap_or_else(|| input.to_owned())
}

fn is_label(text: &str) -> bool {
    let text = text.trim_start_matches('-');
    LABELS.iter().any(|label| text.eq_ignore_ascii_case(label))
}

fn redact_json(value: &mut Value) -> bool {
    let mut changed = false;
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                if is_label(key) {
                    *field = MASK.into();
                    changed = true;
                } else {
                    changed |= redact_json(field);
                }
            }
        }
        Value::Array(args) => {
            let mut hide_next = false;
            for arg in args {
                if hide_next {
                    *arg = MASK.into();
                    changed = true;
                    hide_next = false;
                } else {
                    hide_next = arg.as_str().is_some_and(is_label);
                    changed |= redact_json(arg);
                }
            }
        }
        Value::String(text) => {
            if let Some(redacted) = redact_plain(text) {
                *text = redacted;
                changed = true;
            }
        }
        _ => {}
    }
    changed
}

fn redact_plain(input: &str) -> Option<String> {
    let (prefix, mut rest) = next_secret(input)?;
    let mut output = String::with_capacity(input.len());
    output.push_str(prefix);
    output.push_str(MASK);
    while let Some((before, after)) = next_secret(rest) {
        output.push_str(before);
        output.push_str(MASK);
        rest = after;
    }
    output.push_str(rest);
    Some(output)
}

// Return slices on either side of the secret. Leave quotes, delimiters and
// unrelated bytes alone, including in JSON lines embedded in larger logs.
fn next_secret(input: &str) -> Option<(&str, &str)> {
    for (index, ch) in input.char_indices() {
        let tail = &input[index..];
        match ch {
            '-' => {
                if let Some(after) = after_pem(tail) {
                    return Some((&input[..index], after));
                }
            }
            'p' | 'P' => {
                if let Some((value, after)) = labeled_value(tail) {
                    return Some((&input[..input.len() - value.len()], after));
                }
            }
            // A 32-byte WireGuard key has 43 base64 digits and one padding
            // character. Never take a suffix of a longer identifier.
            '=' if index >= 43 => {
                let start = index - 43;
                let bytes = input.as_bytes();
                if (start == 0 || !base64_digit(bytes[start - 1]))
                    && bytes[start..index].iter().copied().all(base64_digit)
                {
                    return Some((&input[..start], &tail[1..]));
                }
            }
            _ => {}
        }
    }
    None
}

fn base64_digit(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')
}

fn after_pem(text: &str) -> Option<&str> {
    let header = text.strip_prefix("-----BEGIN ")?;
    let (label, body) = header.split_once("-----")?;
    if !label.ends_with("PRIVATE KEY") || label.contains(['\n', '\r']) {
        return None;
    }
    // Truncated diagnostics must not disclose a partial private key.
    let end = format!("-----END {label}-----");
    Some(body.split_once(&end).map_or("", |(_, after)| after))
}

fn labeled_value(text: &str) -> Option<(&str, &str)> {
    let label = LABELS.iter().find(|label| {
        text.get(..label.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(label))
    })?;
    let suffix = &text[label.len()..];
    let quoted = suffix.strip_prefix(['\'', '"']);
    let separator = quoted.unwrap_or(suffix).trim_start_matches([' ', '\t']);
    let value = if let Some(value) = separator.strip_prefix(['=', ':']) {
        value.trim_start_matches([' ', '\t'])
    } else if let Some(arg) = separator.strip_prefix(',').filter(|_| quoted.is_some()) {
        // A JSON argv pair, e.g. ["private-key", "/path/to/key"].
        arg.trim_start_matches([' ', '\t'])
    } else if quoted.is_none() && suffix.len() != separator.len() && !label.contains(' ') {
        separator
    } else {
        return None;
    };
    if value.starts_with(MASK) {
        return None;
    }
    if let Some(after) = after_pem(value) {
        return Some((value, after));
    }
    let (value, end) = if let Some(inner) = value.strip_prefix(['"', '\'']) {
        let quote = value.as_bytes()[0];
        let mut escaped = false;
        let end = inner.bytes().position(|b| {
            let closes = !escaped && b == quote;
            escaped = !escaped && b == b'\\';
            closes
        });
        (inner, end.unwrap_or(inner.len()))
    } else {
        let end = value.find(|c: char| {
            c.is_whitespace() || matches!(c, '\'' | '"' | ',' | ';' | ']' | '}')
        });
        (value, end.unwrap_or(value.len()))
    };
    (end > 0).then(|| (value, &value[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PEER: &str = "12D3KooWJ5LY8zQtCBj8gC1q2Qd2P3MxVQFzYtPJkVhbkF5hY81h";
    const KEY: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcde+/=";

    #[test]
    fn scrubs_config_and_command_arguments_without_losing_context() {
        let config = "[Interface]\r\nPrivateKey = secret\r\n[Peer]\nPresharedKey=psk # note\n";
        assert_eq!(
            redact_sensitive_text(config),
            "[Interface]\r\nPrivateKey = [REDACTED]\r\n[Peer]\nPresharedKey=[REDACTED] # note\n"
        );
        let command = format!(
            "wg set wg-eu private-key '/path with spaces' peer {PEER} preshared-key /run/psk"
        );
        assert_eq!(
            redact_sensitive_text(&command),
            format!("wg set wg-eu private-key '[REDACTED]' peer {PEER} preshared-key [REDACTED]")
        );
    }

    #[test]
    fn masks_padded_keys_not_peer_ids_or_addresses() {
        let context = format!("peer={PEER} ip=192.0.2.1:51820 addr=[2001:db8::1]:443");
        assert_eq!(redact_sensitive_text(&context), context);
        assert_eq!(
            redact_sensitive_text(&format!("key={KEY} {context} alt='{KEY}'")),
            format!("key={MASK} {context} alt='{MASK}'")
        );
    }

    #[test]
    fn removes_complete_and_truncated_private_pem_blocks_only() {
        for kind in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "OPENSSH PRIVATE KEY",
            "ENCRYPTED PRIVATE KEY",
        ] {
            let start = format!("-----BEGIN {kind}-----\nsecret\n");
            let block = format!("{start}-----END {kind}-----");
            assert_eq!(
                redact_sensitive_text(&format!("前 {block} after {start}")),
                "前 [REDACTED] after [REDACTED]"
            );
        }
        let public = "-----BEGIN CERTIFICATE-----\npublic\n-----END CERTIFICATE-----";
        assert_eq!(redact_sensitive_text(public), public);
    }

    #[test]
    fn keeps_escaped_json_strings_and_repeated_redaction_safe() {
        let input = json!({
            "message": "PrivateKey = \"with spaces\"\nPresharedKey = hidden",
            "truncated": "-----BEGIN PRIVATE KEY-----\nsecret",
            "peer": PEER
        });
        let output = redact_sensitive_text(&input.to_string());
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            parsed["message"],
            "PrivateKey = \"[REDACTED]\"\nPresharedKey = [REDACTED]"
        );
        assert_eq!(parsed["truncated"], MASK);
        assert_eq!(parsed["peer"], PEER);
        assert_eq!(redact_sensitive_text(&output), output);
    }

    #[test]
    fn preserves_json_evidence_and_scrubs_only_sensitive_values() {
        let evidence = format!(r#"{{"peer": "{PEER}", "addr":"2001:db8::1", "exit_code":0}}"#);
        assert_eq!(redact_sensitive_text(&evidence), evidence);
        let input = json!({
            "peer": PEER, "addr": "192.0.2.1", "exit_code": 0,
            "PrivateKey": "a\"b", "PRESHARED_KEY": "secret", "key": KEY,
            "command": ["wg", "set", "wg-eu", "private-key", "path with spaces"],
            "pem": "-----BEGIN EC PRIVATE KEY-----\nsecret\n-----END EC PRIVATE KEY-----"
        });
        let output = redact_sensitive_text(&format!("{input}\n"));
        assert!(output.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            json!({
                "peer": PEER, "addr": "192.0.2.1", "exit_code": 0,
                "PrivateKey": MASK, "PRESHARED_KEY": MASK, "key": MASK,
                "command": ["wg", "set", "wg-eu", "private-key", MASK], "pem": MASK
            })
        );
    }
}
