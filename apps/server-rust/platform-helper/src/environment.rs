use crate::{Result, file_error, socket};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt};

struct Record<'a> {
    key: &'a [u8],
    text: &'a [u8],
}

fn ascii_space(ch: &u8) -> bool {
    matches!(ch, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn records(text: &[u8]) -> Result<Vec<Record<'_>>> {
    let mut remaining = text;
    let mut records = Vec::new();
    while !remaining.is_empty() {
        let end = remaining
            .iter()
            .position(|ch| *ch == b'\n')
            .map_or(remaining.len(), |n| n + 1);
        let mut line = &remaining[..end];
        let trimmed = line.trim_ascii_start();
        let assignment = trimmed
            .iter()
            .position(|ch| *ch == b'=')
            .map(|index| (&trimmed[..index], &trimmed[index + 1..]))
            .filter(|(key, _)| {
                let key = key.trim_ascii_end();
                key.first()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == b'_')
                    && key
                        .iter()
                        .all(|ch| ch.is_ascii_alphanumeric() || *ch == b'_')
            });
        let Some((raw_key, raw_value)) = assignment else {
            records.push(Record {
                key: &[],
                text: line,
            });
            remaining = &remaining[end..];
            continue;
        };
        // Go's assignment expression uses ASCII \s, which excludes vertical tab.
        let leading = &line[..line.len() - trimmed.len()];
        let key = raw_key.trim_ascii_end();
        if !leading.iter().all(ascii_space) || !raw_key[key.len()..].iter().all(ascii_space) {
            records.push(Record {
                key: &[],
                text: line,
            });
            remaining = &remaining[end..];
            continue;
        }
        let offset = raw_value
            .iter()
            .position(|ch| !matches!(ch, b' ' | b'\t' | b'\r' | b'\n'))
            .unwrap_or(raw_value.len());
        let value = &raw_value[offset..];
        if let Some(&quote @ (b'\'' | b'"')) = value.first() {
            let start = line.len() - value.len();
            let mut index = start + 1;
            loop {
                if index >= remaining.len() {
                    return Err("EnvironmentFile 存在未闭合引号，拒绝改写".into());
                }
                if quote == b'"' && remaining[index] == b'\\' {
                    index += 2;
                } else if remaining[index] == quote {
                    let end = remaining[index..]
                        .iter()
                        .position(|ch| *ch == b'\n')
                        .map_or(remaining.len(), |n| index + n + 1);
                    line = &remaining[..end];
                    break;
                } else {
                    index += 1;
                }
            }
        } else {
            while line.ends_with(b"\\\n") || line.ends_with(b"\\\r\n") {
                let next = &remaining[line.len()..];
                if next.is_empty() {
                    return Err("EnvironmentFile 存在未完成的续行，拒绝改写".into());
                }
                let end = next
                    .iter()
                    .position(|ch| *ch == b'\n')
                    .map_or(next.len(), |n| n + 1);
                line = &remaining[..line.len() + end];
            }
        }
        records.push(Record { key, text: line });
        remaining = &remaining[line.len()..];
    }
    Ok(records)
}

pub(super) fn run(operation: &str, args: &[String]) -> Result<String> {
    let key_index = if operation == "env-write" { 3 } else { 1 };
    let key = args
        .get(key_index)
        .map_or("ELYSIAN_CADDY_SOCKET", String::as_str);
    if !matches!(key, "ELYSIAN_CADDY_SOCKET" | "ELYSIAN_DOCKER_SOCKET") {
        return Err("不支持的环境配置键".into());
    }
    let text = match fs::metadata(&args[0]) {
        Ok(info) if info.len() > 256 << 10 => {
            return Err("EnvironmentFile 超过 256 KiB，拒绝自动读取或改写".into());
        }
        Ok(_) => fs::read(&args[0]).map_err(|error| file_error("open", &args[0], error))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(file_error("stat", &args[0], error)),
    };
    let records = records(&text)?;
    let mut value = String::new();
    for record in records.iter().filter(|record| record.key == key.as_bytes()) {
        let index = record.text.iter().position(|ch| *ch == b'=').unwrap();
        let text = &record.text[index + 1..];
        let text = String::from_utf8_lossy(text);
        let mut text = text.trim_matches(go_space);
        if text.len() >= 2
            && ((text.starts_with('"') && text.ends_with('"'))
                || (text.starts_with('\'') && text.ends_with('\'')))
        {
            text = &text[1..text.len() - 1];
        }
        if !text.is_empty() {
            socket::validate(text)?;
        }
        value = text.into();
    }
    if operation == "env-read" {
        return Ok(value);
    }
    let value = socket::validate(&args[1])?;
    let mut retained = Vec::new();
    for record in records.iter().filter(|record| record.key != key.as_bytes()) {
        retained.extend_from_slice(record.text);
    }
    if !retained.is_empty() && !retained.ends_with(b"\n") {
        retained.push(b'\n');
    }
    retained.extend_from_slice(format!("{key}={value}\n").as_bytes());
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o666)
        .open(&args[2])
        .map_err(|error| file_error("open", &args[2], error))?
        .write_all(&retained)
        .map_err(|error| file_error("write", &args[2], error))?;
    Ok(String::new())
}

pub(super) fn go_space(ch: char) -> bool {
    ch.is_whitespace()
}
