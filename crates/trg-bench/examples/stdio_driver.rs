use std::io::{self, BufRead, Write};

use serde_json::Value;
use trg_bench::sha256_hex;

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match req.get("op").and_then(Value::as_str).unwrap_or("") {
            "shutdown" => break,
            "prepare" => {
                let _ = writeln!(stdout, "{{\"ok\":true}}");
                let _ = stdout.flush();
            }
            "run" => {
                let scenario = req.get("scenario").and_then(Value::as_str).unwrap_or("");
                let iters = req
                    .get("input")
                    .and_then(|v| v.get("iters"))
                    .and_then(Value::as_u64)
                    .unwrap_or(5_000);
                let mut acc = 0x9E37_79B9_7F4A_7C15u64;
                for i in 0..iters {
                    acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
                }
                let digest = sha256_hex(format!("{scenario}:{acc}").as_bytes());
                let _ = writeln!(
                    stdout,
                    "{{\"ok\":true,\"digest\":\"{digest}\",\"metrics\":{{\"iters\":{iters}}}}}"
                );
                let _ = stdout.flush();
            }
            _ => {
                let _ = writeln!(stdout, "{{\"ok\":false,\"error\":\"unknown op\"}}");
                let _ = stdout.flush();
            }
        }
    }
}
