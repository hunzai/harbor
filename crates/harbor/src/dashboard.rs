//! `harbor dashboard`: a tiny localhost web server (std only, no external assets) for the
//! block explorer, bot market report and exchange status.
use harbor_engine::RpcClient;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const INDEX: &str = include_str!("../../../dashboard/index.html");

struct State {
    data: PathBuf,
    rpc: RpcClient,
}

pub fn serve(data: &Path, http_url: &str, port: u16) -> Result<(), String> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("cannot listen on localhost:{port}: {e}"))?;
    println!("dashboard on http://localhost:{port}/  (chain RPC {http_url}, data {})", data.display());
    let st = Arc::new(State { data: data.to_path_buf(), rpc: RpcClient::new(http_url, None) });
    for conn in listener.incoming().flatten() {
        let st = st.clone();
        std::thread::spawn(move || {
            let _ = handle(conn, &st);
        });
    }
    Ok(())
}

fn respond(mut c: TcpStream, status: &str, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    write!(c, "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len())?;
    c.write_all(body)
}

fn hex_u64(v: &Value) -> u64 {
    u64::from_str_radix(v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0)
}

fn blocks(st: &State, n: u64) -> Result<Value, String> {
    let head = hex_u64(&st.rpc.call("eth_blockNumber", json!([])).map_err(|e| e.to_string())?);
    let mut out = vec![];
    for num in (head.saturating_sub(n - 1)..=head).rev() {
        let b = st.rpc.call("eth_getBlockByNumber", json!([format!("{num:#x}"), false])).map_err(|e| e.to_string())?;
        out.push(json!({
            "number": num, "hash": b["hash"], "timestamp": hex_u64(&b["timestamp"]),
            "txs": b["transactions"].as_array().map_or(0, |t| t.len()),
            "gasUsed": hex_u64(&b["gasUsed"]), "gasLimit": hex_u64(&b["gasLimit"]),
        }));
    }
    Ok(json!({ "head": head, "blocks": out }))
}

fn handle(mut c: TcpStream, st: &State) -> std::io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = [0u8; 2048];
    let n = c.read(&mut buf)?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/").to_string();
    let route = path.split('?').next().unwrap_or("/");
    match route {
        "/" => respond(c, "200 OK", "text/html; charset=utf-8", INDEX.as_bytes()),
        "/api/report" => match std::fs::read(st.data.join("report.json")) {
            Ok(b) => respond(c, "200 OK", "application/json", &b),
            Err(_) => respond(c, "404 Not Found", "application/json", br#"{"error":"no report yet: run `harbor bots`"}"#),
        },
        "/api/blocks" => match blocks(st, 15) {
            Ok(v) => respond(c, "200 OK", "application/json", v.to_string().as_bytes()),
            Err(e) => respond(c, "503 Service Unavailable", "application/json", json!({ "error": e }).to_string().as_bytes()),
        },
        "/api/deployment" => match std::fs::read(st.data.join("deployment.json")) {
            Ok(b) => respond(c, "200 OK", "application/json", &b),
            Err(_) => respond(c, "404 Not Found", "application/json", br#"{"error":"not deployed"}"#),
        },
        _ => respond(c, "404 Not Found", "text/plain", b"not found"),
    }
}
