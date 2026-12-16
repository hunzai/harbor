use crate::jwt::JwtSecret;
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub enum RpcError {
    Transport(String),
    Rpc { code: i64, message: String },
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Transport(m) => write!(f, "transport error: {m}"),
            RpcError::Rpc { code, message } => write!(f, "rpc error {code}: {message}"),
        }
    }
}
impl std::error::Error for RpcError {}

/// Blocking JSON-RPC 2.0 over HTTP. With a `JwtSecret`, every call carries a fresh bearer token.
pub struct RpcClient {
    url: String,
    jwt: Option<JwtSecret>,
    agent: ureq::Agent,
}

impl RpcClient {
    pub fn new(url: &str, jwt: Option<JwtSecret>) -> RpcClient {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build();
        RpcClient { url: url.to_string(), jwt, agent }
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut req = self.agent.post(&self.url);
        if let Some(jwt) = &self.jwt {
            let iat = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
            req = req.set("Authorization", &format!("Bearer {}", jwt.token(iat)));
        }
        let resp: Value = req
            .send_json(body)
            .map_err(|e| RpcError::Transport(e.to_string()))?
            .into_json()
            .map_err(|e| RpcError::Transport(format!("bad json: {e}")))?;
        if let Some(err) = resp.get("error") {
            return Err(RpcError::Rpc {
                code: err["code"].as_i64().unwrap_or(0),
                message: err["message"].as_str().unwrap_or("").to_string(),
            });
        }
        Ok(resp["result"].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// One-shot fake server: returns the raw request text and answers with `reply`.
    fn serve_once(reply: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(idx) = text.find("\r\n\r\n") {
                    let len = text[..idx]
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if buf.len() >= idx + 4 + len {
                        break;
                    }
                }
            }
            let body = reply;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            String::from_utf8_lossy(&buf).to_string()
        });
        (url, h)
    }

    #[test]
    fn call_returns_result_and_sends_bearer() {
        let (url, h) = serve_once(r#"{"jsonrpc":"2.0","id":1,"result":"0x10"}"#);
        let jwt = JwtSecret::generate_from_seed("t");
        let out = RpcClient::new(&url, Some(jwt)).call("eth_blockNumber", json!([])).unwrap();
        assert_eq!(out, "0x10");
        let req = h.join().unwrap().to_ascii_lowercase();
        assert!(req.contains("authorization: bearer "), "request was: {req}");
        assert!(req.contains("eth_blocknumber"));
    }

    #[test]
    fn call_without_jwt_sends_no_auth_header() {
        let (url, h) = serve_once(r#"{"jsonrpc":"2.0","id":1,"result":1}"#);
        RpcClient::new(&url, None).call("x", json!([])).unwrap();
        assert!(!h.join().unwrap().to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn call_maps_error_object() {
        let (url, _h) = serve_once(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"nope"}}"#);
        match RpcClient::new(&url, None).call("x", json!([])) {
            Err(RpcError::Rpc { code, message }) => assert_eq!((code, message.as_str()), (-32000, "nope")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn unreachable_server_is_a_transport_error() {
        let r = RpcClient::new("http://localhost:1", None).call("x", json!([]));
        assert!(matches!(r, Err(RpcError::Transport(_))));
    }
}
