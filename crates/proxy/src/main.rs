use std::env;
use std::io;
use std::net::SocketAddrV4;
use std::time::Duration;

use remote_ops_protocol::{BUILTIN_PSK, DEFAULT_MAX_TRANSFER_BYTES};
use remote_ops_proxy::client::RemoteClient;
use remote_ops_proxy::response::ResponseMode;
use remote_ops_proxy::stdio;
use remote_ops_version::{requests_version, version_text};

struct Config {
    remote: SocketAddrV4,
    psk: Vec<u8>,
    timeout: Duration,
    max_transfer_bytes: u64,
    response_mode: ResponseMode,
}

fn main() {
    if requests_version(env::args().skip(1)) {
        print!("{}", version_text("remote-ops-proxy"));
        return;
    }
    let config = parse_args().unwrap_or_else(|message| {
        eprintln!("{message}");
        std::process::exit(2);
    });
    let mut client = RemoteClient::with_psk(
        config.remote,
        config.timeout,
        config.max_transfer_bytes,
        config.psk,
    );
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    if let Err(error) = stdio::serve(
        &mut stdin.lock(),
        &mut stdout,
        &mut client,
        config.response_mode,
    ) {
        eprintln!("MCP stdio failed: {error}");
    }
}

fn parse_args() -> Result<Config, String> {
    parse_args_from(env::args().skip(1))
}

fn parse_args_from(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
    let mut remote = "192.168.43.106:8022".parse().expect("valid default remote");
    let mut timeout_ms = 310_000u64;
    let mut max_transfer_bytes = DEFAULT_MAX_TRANSFER_BYTES;
    let mut psk = BUILTIN_PSK.to_vec();
    let mut response_mode = ResponseMode::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--remote" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--remote requires IPv4:PORT".to_string())?;
                remote = value
                    .parse::<SocketAddrV4>()
                    .map_err(|_| "--remote requires a valid IPv4:PORT".to_string())?;
                if remote.port() == 0 {
                    return Err("--remote port must be in range 1..=65535".to_string());
                }
            }
            "--timeout-ms" => timeout_ms = parse_u64(args.next(), "--timeout-ms")?,
            "--max-transfer-bytes" => max_transfer_bytes = parse_u64(args.next(), "--max-transfer-bytes")?,
            "--psk" => {
                psk = args.next().filter(|value| !value.is_empty())
                    .ok_or("--psk requires a non-empty value")?.into_bytes();
            }
            "--response-mode" => {
                let value = args.next().ok_or("--response-mode requires compact or full")?;
                response_mode = ResponseMode::parse(&value)?;
            }
            "--help" | "-h" => return Err("usage: remote-ops-proxy [--remote IPv4:PORT] [--timeout-ms 310000] [--max-transfer-bytes 4294967296] [--response-mode compact|full] [--psk SECRET] [--version]".to_string()),
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }
    if timeout_ms == 0 || max_transfer_bytes == 0 {
        return Err("timeouts and transfer limit must be greater than zero".to_string());
    }
    Ok(Config {
        remote,
        psk,
        timeout: Duration::from_millis(timeout_ms),
        max_transfer_bytes,
        response_mode,
    })
}

fn parse_u64(value: Option<String>, name: &str) -> Result<u64, String> {
    value
        .ok_or_else(|| format!("{name} requires a value"))?
        .parse()
        .map_err(|_| format!("{name} requires a positive integer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Result<Config, String> {
        parse_args_from(values.iter().map(|value| value.to_string()))
    }

    #[test]
    fn remote_defaults_and_can_be_overridden() {
        assert_eq!(args(&[]).unwrap().remote.to_string(), "192.168.43.106:8022");
        assert_eq!(
            args(&["--remote", "127.0.0.1:9000"])
                .unwrap()
                .remote
                .to_string(),
            "127.0.0.1:9000"
        );
    }

    #[test]
    fn response_mode_defaults_to_compact_and_can_be_overridden() {
        assert_eq!(args(&[]).unwrap().response_mode, ResponseMode::Compact);
        assert_eq!(
            args(&["--response-mode", "full"]).unwrap().response_mode,
            ResponseMode::Full
        );
        for values in [
            &["--response-mode"][..],
            &["--response-mode", "unknown"][..],
        ] {
            assert!(args(values).is_err());
        }
    }

    #[test]
    fn psk_defaults_to_builtin_and_accepts_nonempty_utf8() {
        assert_eq!(args(&[]).unwrap().psk, BUILTIN_PSK);
        assert_eq!(
            args(&["--psk", "测试 密钥"]).unwrap().psk,
            "测试 密钥".as_bytes()
        );
        assert!(args(&["--psk"]).is_err());
        assert!(args(&["--psk", ""]).is_err());
    }

    #[test]
    fn remote_requires_valid_ipv4_and_nonzero_port() {
        for values in [
            &["--remote"][..],
            &["--remote", "localhost:8022"][..],
            &["--remote", "127.0.0.1"][..],
            &["--remote", "127.0.0.1:0"][..],
            &["--remote", "127.0.0.1:65536"][..],
        ] {
            assert!(args(values).is_err(), "accepted {values:?}");
        }
    }
}
