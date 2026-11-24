//! Query embedding through Ollama.

use async_trait::async_trait;
use serde::Deserialize;

use crate::config::{StoreConfig, DEFAULT_EMBED_CONNECT_TIMEOUT, MAX_INPUT_CHARS};
use crate::error::{StoreError, StoreResult};

/// Turns text into embedding vectors.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Embed every input; an empty slice is an `Embed` error.
    async fn embed(&self, inputs: &[String]) -> StoreResult<Vec<Vec<f32>>>;
}

/// Cut `text` to at most `max_chars` characters, on a char boundary.
pub fn bound_input(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

#[derive(Deserialize)]
struct EmbedResponse {
    embeddings: Vec<Vec<f32>>,
}

/// Parse an Ollama `/api/embed` response body.
pub fn parse_embed_response(body: &str) -> StoreResult<Vec<Vec<f32>>> {
    serde_json::from_str::<EmbedResponse>(body)
        .map(|r| r.embeddings)
        .map_err(|e| StoreError::Embed {
            reason: format!("invalid embed response: {e}"),
        })
}

/// Embedder backed by an Ollama server.
pub struct OllamaEmbedder {
    client: reqwest::Client,
    url: String,
    model: String,
}

impl OllamaEmbedder {
    /// Build a client with the configured timeouts.
    pub fn new(cfg: &StoreConfig) -> StoreResult<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(DEFAULT_EMBED_CONNECT_TIMEOUT)
            .timeout(cfg.embed_timeout)
            .build()
            .map_err(|e| StoreError::Embed {
                reason: e.to_string(),
            })?;
        Ok(Self {
            client,
            url: cfg.ollama_url.trim_end_matches('/').to_string(),
            model: cfg.embed_model.clone(),
        })
    }
}

#[async_trait]
impl Embedder for OllamaEmbedder {
    async fn embed(&self, inputs: &[String]) -> StoreResult<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Err(StoreError::Embed {
                reason: "no inputs".to_string(),
            });
        }
        let bounded: Vec<&str> = inputs
            .iter()
            .map(|s| bound_input(s, MAX_INPUT_CHARS))
            .collect();
        let body = serde_json::json!({ "model": self.model, "input": bounded });
        let resp = self
            .client
            .post(format!("{}/api/embed", self.url))
            .json(&body)
            .send()
            .await
            .map_err(|e| StoreError::Embed {
                reason: e.to_string(),
            })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| StoreError::Embed {
            reason: e.to_string(),
        })?;
        if !status.is_success() {
            return Err(StoreError::Embed {
                reason: format!("{status}: {text}"),
            });
        }
        parse_embed_response(&text)
    }
}

/// Deterministic embedder for tests: the same text always gives the same vector.
pub struct FakeEmbedder {
    /// Width of produced vectors.
    pub dim: usize,
}

#[async_trait]
impl Embedder for FakeEmbedder {
    async fn embed(&self, inputs: &[String]) -> StoreResult<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Err(StoreError::Embed {
                reason: "no inputs".to_string(),
            });
        }
        Ok(inputs
            .iter()
            .map(|text| {
                let seed = u16::try_from(text.chars().count()).unwrap_or(u16::MAX);
                (0..self.dim)
                    .map(|i| {
                        let step = u16::try_from(i).unwrap_or(u16::MAX);
                        f32::from(seed.saturating_add(step))
                    })
                    .collect()
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn cfg_for(port: u16) -> StoreConfig {
        let url = format!("http://127.0.0.1:{port}");
        StoreConfig::from_env(&|k| match k {
            "ARIADNE_OLLAMA_URL" => Some(url.clone()),
            "ARIADNE_EMBED_TIMEOUT_SECS" => Some("5".to_string()),
            _ => None,
        })
    }

    /// Serve one canned response; returns the port and the captured request.
    async fn serve_once(
        status_line: &'static str,
        body: &'static str,
    ) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = sock.read(&mut chunk).await.expect("read");
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if buf.len() >= split + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
            sock.shutdown().await.ok();
            String::from_utf8_lossy(&buf).to_string()
        });
        (port, handle)
    }

    #[test]
    fn bound_input_short_unchanged() {
        assert_eq!(bound_input("abc", 10), "abc");
    }

    #[test]
    fn bound_input_truncates_on_char_boundary() {
        let e = char::from_u32(0x00E9).expect("char");
        let s: String = std::iter::repeat_n(e, 5).collect();
        let cut = bound_input(&s, 3);
        assert_eq!(cut.chars().count(), 3);
        assert!(s.starts_with(cut));
    }

    #[test]
    fn parse_ok() {
        let v = parse_embed_response(r#"{"embeddings":[[1.0,2.0]]}"#).expect("parse");
        assert_eq!(v, vec![vec![1.0, 2.0]]);
    }

    #[test]
    fn parse_missing_embeddings() {
        assert!(matches!(
            parse_embed_response("{}"),
            Err(StoreError::Embed { .. })
        ));
    }

    #[tokio::test]
    async fn fake_embedder_returns_vector() {
        let f = FakeEmbedder { dim: 4 };
        let v = f.embed(&["abc".to_string()]).await.expect("embed");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].len(), 4);
        assert!(f.embed(&[]).await.is_err());
        let again = f.embed(&["abc".to_string()]).await.expect("embed");
        assert_eq!(v, again);
    }

    #[tokio::test]
    async fn ollama_embedder_posts_and_parses() {
        let (port, req) = serve_once("200 OK", r#"{"embeddings":[[0.5,0.25]]}"#).await;
        let e = OllamaEmbedder::new(&cfg_for(port)).expect("new");
        let v = e.embed(&["hello".to_string()]).await.expect("embed");
        assert_eq!(v, vec![vec![0.5, 0.25]]);
        let seen = req.await.expect("join");
        assert!(seen.starts_with("POST /api/embed"));
        assert!(seen.contains("hello"));
        assert!(seen.contains("nomic-embed-text"));
        assert!(e.embed(&[]).await.is_err());
    }

    #[tokio::test]
    async fn ollama_embedder_non_2xx_is_embed_error() {
        let (port, _req) = serve_once("500 Internal Server Error", "boom").await;
        let e = OllamaEmbedder::new(&cfg_for(port)).expect("new");
        let err = e.embed(&["x".to_string()]).await.err();
        match err {
            Some(StoreError::Embed { reason }) => {
                assert!(reason.contains("500"));
                assert!(reason.contains("boom"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn ollama_embedder_unreachable_is_embed_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let mut cfg = cfg_for(port);
        cfg.embed_timeout = Duration::from_secs(2);
        let e = OllamaEmbedder::new(&cfg).expect("new");
        assert!(matches!(
            e.embed(&["x".to_string()]).await,
            Err(StoreError::Embed { .. })
        ));
    }
}
