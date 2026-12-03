use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn workspace_root() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .ok_or("failed to resolve workspace root from CARGO_MANIFEST_DIR")?;
    Ok(root.to_path_buf())
}

/// Parses a flat or nested indentation-based YAML mapping file (as consumed by `rust-i18n`)
/// into full dot-separated keys -> scalar string values, rejecting duplicate keys and syntax errors.
fn parse_locale_yaml(src: &str, label: &str) -> Result<BTreeMap<String, String>, String> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut seen_sections: BTreeSet<String> = BTreeSet::new();

    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if line[indent..].starts_with('\t') {
            return Err(format!(
                "{label}:{line_no}: tab indentation is not allowed in YAML"
            ));
        }

        while let Some(&(top_indent, _)) = stack.last() {
            if top_indent >= indent {
                stack.pop();
            } else {
                break;
            }
        }

        let content = &line[indent..];
        let Some(colon_idx) = find_key_colon(content) else {
            return Err(format!(
                "{label}:{line_no}: expected `key: value`, got `{content}`"
            ));
        };

        let raw_key = content[..colon_idx].trim();
        let key = raw_key
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                raw_key
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
            })
            .unwrap_or(raw_key);
        if key.is_empty() {
            return Err(format!("{label}:{line_no}: empty YAML key"));
        }

        let full_key = if stack.is_empty() {
            key.to_owned()
        } else {
            let mut path = String::new();
            for (_, seg) in &stack {
                path.push_str(seg);
                path.push('.');
            }
            path.push_str(key);
            path
        };

        let raw_val = content[colon_idx + 1..].trim();
        if raw_val.is_empty() || raw_val.starts_with('#') {
            if !seen_sections.insert(full_key.clone()) {
                return Err(format!(
                    "{label}:{line_no}: duplicate YAML mapping section `{full_key}`"
                ));
            }
            stack.push((indent, key.to_owned()));
            continue;
        }

        let value = parse_yaml_scalar(raw_val)
            .map_err(|err| format!("{label}:{line_no} ({full_key}): {err}"))?;
        if entries.insert(full_key.clone(), value).is_some() {
            return Err(format!(
                "{label}:{line_no}: duplicate locale key `{full_key}`"
            ));
        }
    }

    Ok(entries)
}

fn find_key_colon(s: &str) -> Option<usize> {
    let mut in_double = false;
    let mut in_single = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b':' if !in_double
                && !in_single
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_yaml_scalar(raw: &str) -> Result<String, String> {
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => {
                        return Err(
                            "unterminated escape sequence in double-quoted value".to_owned()
                        );
                    }
                }
            } else if ch == '"' {
                closed = true;
                break;
            } else {
                out.push(ch);
            }
        }
        if !closed {
            return Err("unterminated double-quoted string".to_owned());
        }
        let trailing = chars.as_str().trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(format!(
                "unexpected trailing tokens `{trailing}` after string"
            ));
        }
        return Ok(out);
    }

    if let Some(rest) = raw.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    let _ = chars.next();
                    out.push('\'');
                } else {
                    closed = true;
                    break;
                }
            } else {
                out.push(ch);
            }
        }
        if !closed {
            return Err("unterminated single-quoted string".to_owned());
        }
        let trailing: String = chars.collect();
        let trailing = trailing.trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(format!(
                "unexpected trailing tokens `{trailing}` after string"
            ));
        }
        return Ok(out);
    }

    let unquoted = match raw.find(" #") {
        Some(idx) => raw[..idx].trim(),
        None => raw.trim(),
    };
    Ok(unquoted.to_owned())
}

/// Extracts all `%{name}` interpolation placeholders and their occurrence counts.
/// Fails on malformed placeholders such as unclosed `%{foo` or empty `%{}`.
fn extract_placeholders(value: &str) -> Result<BTreeMap<String, usize>, String> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let bytes = value.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'%' && bytes[i + 1] == b'{' {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'}' {
                end += 1;
            }
            if end >= bytes.len() {
                return Err(format!("unclosed placeholder in `{value}`"));
            }
            let name = value[start..end].trim();
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(format!(
                    "invalid placeholder `%{{{}}}` in `{value}`",
                    &value[start..end]
                ));
            }
            *counts.entry(name.to_owned()).or_insert(0) += 1;
            i = end + 1;
        } else {
            i += 1;
        }
    }

    Ok(counts)
}

#[test]
fn locales_zh_cn_and_en_us_are_strictly_symmetric_non_empty_and_placeholder_aligned() -> TestResult
{
    let root = workspace_root()?;
    let zh_path = root.join("locales").join("zh-CN.yml");
    let en_path = root.join("locales").join("en-US.yml");

    let zh_src = fs::read_to_string(&zh_path)?;
    let en_src = fs::read_to_string(&en_path)?;

    let zh_map = parse_locale_yaml(&zh_src, "locales/zh-CN.yml")?;
    let en_map = parse_locale_yaml(&en_src, "locales/en-US.yml")?;

    assert!(
        zh_map.len() >= 100,
        "unexpectedly small zh-CN locale map ({} keys)",
        zh_map.len()
    );
    assert!(
        en_map.len() >= 100,
        "unexpectedly small en-US locale map ({} keys)",
        en_map.len()
    );

    let zh_keys: BTreeSet<&String> = zh_map.keys().collect();
    let en_keys: BTreeSet<&String> = en_map.keys().collect();

    let missing_in_en: Vec<&String> = zh_keys.difference(&en_keys).copied().collect();
    let missing_in_zh: Vec<&String> = en_keys.difference(&zh_keys).copied().collect();

    assert!(
        missing_in_en.is_empty() && missing_in_zh.is_empty(),
        "locale key asymmetry detected:\n  missing in en-US.yml: {:?}\n  missing in zh-CN.yml: {:?}",
        missing_in_en,
        missing_in_zh
    );

    let mut empty_values = Vec::new();
    let mut placeholder_mismatches = Vec::new();

    for (key, zh_val) in &zh_map {
        let Some(en_val) = en_map.get(key) else {
            continue;
        };

        if zh_val.trim().is_empty() {
            empty_values.push(format!("zh-CN.yml:{key}"));
        }
        if en_val.trim().is_empty() {
            empty_values.push(format!("en-US.yml:{key}"));
        }

        let zh_ph =
            extract_placeholders(zh_val).map_err(|err| format!("zh-CN.yml:{key}: {err}"))?;
        let en_ph =
            extract_placeholders(en_val).map_err(|err| format!("en-US.yml:{key}: {err}"))?;

        if zh_ph != en_ph {
            placeholder_mismatches.push(format!(
                "{key}: zh-CN={zh_ph:?} vs en-US={en_ph:?} (zh=`{zh_val}`, en=`{en_val}`)"
            ));
        }
    }

    assert!(
        empty_values.is_empty(),
        "empty locale values are forbidden: {:?}",
        empty_values
    );
    assert!(
        placeholder_mismatches.is_empty(),
        "locale interpolation placeholder mismatch:\n{}",
        placeholder_mismatches.join("\n")
    );
    Ok(())
}

#[test]
fn locale_parser_and_placeholder_checker_catch_regressions() {
    let dup_yaml = "a:\n  k: \"one\"\n  k: \"two\"\n";
    assert!(parse_locale_yaml(dup_yaml, "dup.yml").is_err());

    let ok_yaml = "root:\n  msg: \"Hello %{name}, %{count} items (v%{ver})\"\n";
    let parsed = parse_locale_yaml(ok_yaml, "ok.yml");
    assert!(parsed.is_ok());
    if let Ok(map) = parsed {
        let val = map.get("root.msg").map(String::as_str).unwrap_or("");
        let ph = extract_placeholders(val);
        assert_eq!(
            ph,
            Ok(BTreeMap::from([
                ("count".to_owned(), 1),
                ("name".to_owned(), 1),
                ("ver".to_owned(), 1),
            ]))
        );
    }

    assert!(extract_placeholders("broken %{ver").is_err());
    assert!(extract_placeholders("empty %{}").is_err());
}
