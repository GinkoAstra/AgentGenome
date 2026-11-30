//! Minimal deterministic YAML subset & Markdown frontmatter parser (`core::protocol`).
//! Supports K8s-style block mappings, block sequences (`- item` & `- k: v`), inline `[...]`/`{...}`,
//! scalar types, and `---` frontmatter — zero external crate dependencies.

use super::error::{Error, Result};
use serde_json::{Map, Number, Value};

pub(crate) fn split_frontmatter(raw: &str) -> Result<(Value, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start();
    let Some(rest) = trimmed.strip_prefix("---\n") else {
        return Err(Error::invalid(
            "agent markdown must start with `---` YAML frontmatter",
        ));
    };
    let Some(end_idx) = rest.find("\n---\n") else {
        return Err(Error::invalid(
            "agent markdown missing closing `---` frontmatter delimiter",
        ));
    };
    let yaml_part = &rest[..end_idx];
    let body = rest[end_idx + 5..].trim().to_owned();
    let header = parse_yaml_doc(yaml_part)?;
    Ok((header, body))
}

pub(crate) fn parse_yaml_doc(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed)
            .map_err(|e| Error::invalid(format!("invalid JSON/YAML document: {e}")));
    }
    let normalized = raw.replace("\r\n", "\n");
    let mut lines = Vec::new();
    for (line_no, raw_line) in normalized.lines().enumerate() {
        let clean = strip_comment(raw_line).trim_end();
        if clean.trim().is_empty() || clean.trim() == "---" {
            continue;
        }
        let indent = clean.bytes().take_while(|b| *b == b' ').count();
        if clean.as_bytes().get(indent) == Some(&b'\t') {
            return Err(Error::invalid(format!(
                "YAML line {}: tabs are not allowed for indentation",
                line_no + 1
            )));
        }
        lines.push((indent, clean[indent..].to_owned()));
    }
    if lines.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let mut idx = 0;
    let first_indent = lines[0].0;
    parse_block(&lines, &mut idx, first_indent)
}

fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return &line[..i];
            }
            _ => {}
        }
    }
    line
}

fn parse_block(lines: &[(usize, String)], idx: &mut usize, base_indent: usize) -> Result<Value> {
    if *idx >= lines.len() {
        return Ok(Value::Null);
    }
    if lines[*idx].1.starts_with("- ") || lines[*idx].1 == "-" {
        parse_seq(lines, idx, base_indent)
    } else {
        parse_map(lines, idx, base_indent)
    }
}

fn parse_seq(lines: &[(usize, String)], idx: &mut usize, base_indent: usize) -> Result<Value> {
    let mut arr = Vec::new();
    while *idx < lines.len() {
        let (indent, ref content) = lines[*idx];
        if indent < base_indent {
            break;
        }
        if indent > base_indent {
            return Err(Error::invalid(format!(
                "unexpected sequence indentation at `{content}`"
            )));
        }
        let Some(rest) = content
            .strip_prefix("- ")
            .or_else(|| content.strip_prefix('-'))
        else {
            break;
        };
        let rest = rest.trim();
        *idx += 1;
        if rest.is_empty() {
            if *idx < lines.len() && lines[*idx].0 > base_indent {
                let child_indent = lines[*idx].0;
                arr.push(parse_block(lines, idx, child_indent)?);
            } else {
                arr.push(Value::Null);
            }
        } else if is_key_value_head(rest) {
            let mut sub = vec![(base_indent + 2, rest.to_owned())];
            while *idx < lines.len() && lines[*idx].0 > base_indent {
                sub.push((lines[*idx].0, lines[*idx].1.as_str().to_owned()));
                *idx += 1;
            }
            let mut sub_idx = 0;
            arr.push(parse_map(&sub, &mut sub_idx, base_indent + 2)?);
        } else {
            arr.push(parse_inline(rest)?);
        }
    }
    Ok(Value::Array(arr))
}

fn parse_map(lines: &[(usize, String)], idx: &mut usize, base_indent: usize) -> Result<Value> {
    let mut map = Map::new();
    while *idx < lines.len() {
        let (indent, ref content) = lines[*idx];
        if indent < base_indent {
            break;
        }
        if indent > base_indent || content.starts_with("- ") || content == "-" {
            break;
        }
        let Some((key, rest)) = split_key_value(content) else {
            return Err(Error::invalid(format!(
                "expected `key: value` at `{content}`"
            )));
        };
        *idx += 1;
        let val = if rest.is_empty() {
            if *idx < lines.len() && lines[*idx].0 > base_indent {
                let child_indent = lines[*idx].0;
                parse_block(lines, idx, child_indent)?
            } else {
                Value::Null
            }
        } else {
            parse_inline(rest)?
        };
        map.insert(key, val);
    }
    Ok(Value::Object(map))
}

fn is_key_value_head(s: &str) -> bool {
    !s.starts_with('{')
        && !s.starts_with('[')
        && !s.starts_with('"')
        && split_key_value(s).is_some()
}

fn split_key_value(s: &str) -> Option<(String, &str)> {
    let colon = s.find(':')?;
    let key = s[..colon].trim();
    if key.is_empty() {
        return None;
    }
    let after = &s[colon + 1..];
    if !after.is_empty() && !after.starts_with(' ') {
        return None;
    }
    Some((unquote(key), after.trim()))
}

fn parse_inline(raw: &str) -> Result<Value> {
    let s = raw.trim();
    if s == "null" || s == "~" {
        return Ok(Value::Null);
    }
    if s == "true" {
        return Ok(Value::Bool(true));
    }
    if s == "false" {
        return Ok(Value::Bool(false));
    }
    if let Ok(i) = s.parse::<i64>() {
        return Ok(Value::Number(Number::from(i)));
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        let inner = inner.trim();
        if inner.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }
        let mut items = Vec::new();
        for part in split_top_level(inner, ',') {
            items.push(parse_inline(part)?);
        }
        return Ok(Value::Array(items));
    }
    if let Some(inner) = s.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
        let inner = inner.trim();
        if inner.is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        let mut map = Map::new();
        for part in split_top_level(inner, ',') {
            let Some((k, v)) = split_key_value(part.trim()) else {
                return Err(Error::invalid(format!("invalid inline map entry `{part}`")));
            };
            map.insert(k, parse_inline(v)?);
        }
        return Ok(Value::Object(map));
    }
    Ok(Value::String(unquote(s)))
}

fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_q = false;
    let mut start = 0;
    for (i, ch) in s.char_indices() {
        match ch {
            '"' | '\'' => in_q = !in_q,
            '[' | '{' if !in_q => depth += 1,
            ']' | '}' if !in_q => depth -= 1,
            c if c == sep && !in_q && depth == 0 => {
                out.push(s[start..i].trim());
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn unquote(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}
