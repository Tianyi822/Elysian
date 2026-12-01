use crate::{Result, file_error, socket};
use elysian_go_compat::repair_json;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde::Deserialize;
use serde_json::Value;
use std::{fs::File, io::Read, process::Stdio, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{Instant, sleep, timeout},
};

const MAXIMUM_CONFIG_BYTES: u64 = 4 << 20;

pub(super) fn read_config(path: &str) -> Result<Value> {
    let mut body = Vec::new();
    File::open(path)
        .map_err(|error| file_error("open", path, error))?
        .take(MAXIMUM_CONFIG_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|error| file_error("read", path, error))?;
    if body.len() as u64 > MAXIMUM_CONFIG_BYTES {
        return Err("Caddy 配置响应超过 4 MiB".into());
    }
    let repaired = repair_json(&body);
    if !within_json_depth(&repaired) {
        return Err("Caddy 配置不是有效 JSON".into());
    }
    let mut parser = serde_json::Deserializer::from_slice(&repaired);
    parser.disable_recursion_limit();
    let value = Value::deserialize(&mut parser).map_err(|_| "Caddy 配置不是有效 JSON")?;
    parser.end().map_err(|_| "Caddy 配置不是有效 JSON")?;
    if !value.is_null() && !value.is_object() {
        return Err("Caddy 配置必须是 JSON 对象或 null".into());
    }
    Ok(value)
}

fn within_json_depth(body: &[u8]) -> bool {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for byte in body {
        if quoted {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth > 10_000 {
                        return false;
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    true
}

pub(super) fn loopback(address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else {
        return false;
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        && !port.is_empty()
        && port.bytes().all(|ch| ch.is_ascii_digit())
}

pub(super) fn normalize_servers(config: &mut Value, temporary: &str, original: &str) {
    if let Some(servers) = config.pointer_mut("/apps/http/servers") {
        normalize(servers, temporary, original);
    }
}

fn normalize(value: &mut Value, temporary: &str, original: &str) {
    match value {
        Value::Object(object) => {
            if object
                .get("handler")
                .is_some_and(|value| value == "file_server")
                && let Some(Value::Array(hide)) = object.get_mut("hide")
            {
                for path in hide {
                    if path == temporary {
                        *path = original.into();
                    }
                }
            }
            for child in object.values_mut() {
                normalize(child, temporary, original);
            }
        }
        Value::Array(array) => {
            for child in array {
                normalize(child, temporary, original);
            }
        }
        _ => {}
    }
}

pub(super) fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| equal(a, b)))
        }
        _ => left == right,
    }
}

// Go unmarshals JSON numbers into float64 and marshals map keys in lexical order.
pub(super) fn encode(value: &Value) -> String {
    match value {
        Value::Number(number) => {
            let number = number
                .as_f64()
                .expect("JSON parser rejects nonfinite numbers");
            if number != 0.0 && (number.abs() < 1e-6 || number.abs() >= 1e21) {
                let text = format!("{number:e}");
                let (mantissa, exponent) = text.split_once('e').unwrap();
                let exponent: i32 = exponent.parse().unwrap();
                format!("{mantissa}e{exponent:+}")
            } else {
                number.to_string()
            }
        }
        Value::String(text) => serde_json::to_string(text)
            .unwrap()
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026")
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029"),
        Value::Object(object) => {
            let fields = object
                .iter()
                .map(|(key, value)| {
                    format!("{}:{}", encode(&Value::String(key.clone())), encode(value))
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(encode).collect::<Vec<_>>().join(",")
        ),
        _ => value.to_string(),
    }
}

struct ProcessGroup(Option<Pid>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }
}

async fn fetch(connection: &[String], output: &str, budget: Duration) -> bool {
    let mut command = Command::new("curl");
    command
        .args([
            "-sS",
            "--noproxy",
            "*",
            "--connect-timeout",
            "2",
            "--max-time",
            &budget.as_secs_f64().to_string(),
            "--max-filesize",
            &MAXIMUM_CONFIG_BYTES.to_string(),
            "-o",
            output,
            "-w",
            "%{http_code}",
        ])
        .args(connection)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command.process_group(0);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let mut group = ProcessGroup(child.id().map(|id| Pid::from_raw(id as i32)));
    let mut pipe = child.stdout.take().unwrap().take(16);
    let mut output = Vec::new();
    let result = timeout(budget, async {
        tokio::try_join!(child.wait(), pipe.read_to_end(&mut output))
    })
    .await;
    if let Ok(Ok((status, _))) = result {
        group.0 = None;
        return status.success() && output == b"200";
    }
    drop(group);
    let _ = child.kill().await;
    false
}

pub(super) async fn wait(args: &[String]) -> Result<()> {
    let invalid = "Caddy 验证预算无效";
    let attempts = args[3].parse::<i64>().map_err(|_| invalid)?;
    let interval = go_float(&args[4]).ok_or(invalid)?;
    let seconds = go_float(&args[5]).ok_or(invalid)?;
    if attempts < 1
        || !interval.is_finite()
        || interval < 0.0
        || !seconds.is_finite()
        || seconds <= 0.0
        || seconds > 30.0
    {
        return Err(invalid.into());
    }
    let connection = if args[0].starts_with("unix:/") {
        let path = &args[0][5..];
        vec![
            "--unix-socket".into(),
            socket::validate(path)?.into(),
            "http://localhost/config/".into(),
        ]
    } else if let Some(address) = args[0]
        .strip_prefix("tcp:")
        .filter(|address| loopback(address))
    {
        vec![format!("http://{address}/config/")]
    } else {
        return Err("Caddy 验证端点无效".into());
    };
    // Preserve Go's nanosecond truncation for subnanosecond budgets.
    let deadline = Instant::now() + Duration::from_nanos((seconds * 1e9) as u64);
    for attempt in 0..attempts {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if fetch(&connection, &args[1], remaining.min(Duration::from_secs(5))).await
            && let Ok(actual) = read_config(&args[1])
        {
            let matches = args[2].is_empty()
                || read_config(&args[2]).is_ok_and(|expected| equal(&expected, &actual));
            if matches && Instant::now() < deadline {
                return Ok(());
            }
        }
        let pause = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .min(interval);
        if pause > 0.0 && attempt + 1 < attempts {
            sleep(Duration::from_nanos((pause * 1e9) as u64)).await;
        }
    }
    Err("Caddy 管理 API 在总验证预算内未就绪或配置不一致".into())
}

fn go_float(text: &str) -> Option<f64> {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        let (mantissa, exponent) = hex.split_once(['p', 'P'])?;
        let mantissa = mantissa.strip_prefix('_').unwrap_or(mantissa);
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if !digits_with_separators(exponent, false)
            || !mantissa
                .split('.')
                .all(|part| part.is_empty() || digits_with_separators(part, true))
            || mantissa.bytes().filter(|ch| *ch == b'.').count() > 1
            || !mantissa.bytes().any(|ch| ch.is_ascii_hexdigit())
        {
            return None;
        }
        let source = std::ffi::CString::new(text.replace('_', "")).ok()?;
        let mut end = std::ptr::null_mut();
        // This standalone process retains the C locale. strtod supplies correctly rounded
        // hexadecimal conversion, including subnormals, after Go syntax validation above.
        let value = unsafe { nix::libc::strtod(source.as_ptr(), &mut end) };
        return (end
            == source
                .as_ptr()
                .wrapping_add(source.as_bytes().len())
                .cast_mut())
        .then_some(value);
    }
    let bytes = text.as_bytes();
    if bytes.iter().enumerate().any(|(i, ch)| {
        *ch == b'_'
            && (i == 0
                || !bytes[i - 1].is_ascii_digit()
                || !bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
    }) {
        return None;
    }
    text.replace('_', "").parse().ok()
}

fn digits_with_separators(text: &str, hexadecimal: bool) -> bool {
    let digit = |ch: u8| {
        if hexadecimal {
            ch.is_ascii_hexdigit()
        } else {
            ch.is_ascii_digit()
        }
    };
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.iter().enumerate().all(|(index, ch)| {
            digit(*ch)
                || (*ch == b'_'
                    && index > 0
                    && digit(bytes[index - 1])
                    && bytes.get(index + 1).is_some_and(|ch| digit(*ch)))
        })
}
