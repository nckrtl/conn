//! Loopback HTTP stub, settings fixtures, and scripted agent provider for text generation tests.

use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use crate::TextGenerators;

#[derive(Clone, Debug, Default)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

type Answer = Arc<dyn Fn(&Recorded) -> (u16, String) + Send + Sync>;

/// A loopback HTTP/1.1 server that records each request and answers from `answer`.
pub struct Stub {
    pub base: String,
    pub requests: Arc<Mutex<Vec<Recorded>>>,
    answer: Arc<Mutex<Answer>>,
}

impl std::fmt::Debug for Stub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stub")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Stub {
    pub async fn start(
        answer: impl Fn(&Recorded) -> (u16, String) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub listener");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("stub listener addr")
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let answer: Arc<Mutex<Answer>> = Arc::new(Mutex::new(Arc::new(answer)));
        let (log, script) = (requests.clone(), answer.clone());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (log, script) = (log.clone(), script.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head_end, length) = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                            let length = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            break (end + 4, length);
                        }
                    };
                    while buf.len() < head_end + length {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let mut lines = head.split("\r\n");
                    let mut first = lines.next().unwrap_or_default().split(' ');
                    let recorded = Recorded {
                        method: first.next().unwrap_or_default().to_owned(),
                        path: first.next().unwrap_or_default().to_owned(),
                        headers: lines
                            .filter_map(|l| l.split_once(':'))
                            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
                            .collect(),
                        body: String::from_utf8_lossy(&buf[head_end..]).into_owned(),
                    };
                    let answer = conn_support::lock(&script).clone();
                    let (status, text) = answer(&recorded);
                    conn_support::lock(&log).push(recorded);
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        Self {
            base,
            requests,
            answer,
        }
    }

    pub fn answer(&self, answer: impl Fn(&Recorded) -> (u16, String) + Send + Sync + 'static) {
        *conn_support::lock(&self.answer) = Arc::new(answer);
    }

    pub fn taken(&self) -> Vec<Recorded> {
        std::mem::take(&mut *conn_support::lock(&self.requests))
    }
}

#[derive(Debug)]
pub struct Fixture {
    pub generators: TextGenerators,
    pub settings: Arc<Mutex<Map<String, Value>>>,
    _dir: TempDir,
}

#[derive(Debug)]
pub struct TempDir(pub std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "conn-textgen-{name}-{}-{}",
        std::process::id(),
        conn_support::time::now_ms()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    TempDir(dir)
}

pub fn fixture(name: &str, settings: Value) -> Fixture {
    let dir = temp_dir(name);
    let Value::Object(map) = settings else {
        panic!("settings must be an object")
    };
    let settings = Arc::new(Mutex::new(map));
    let read = settings.clone();
    Fixture {
        generators: TextGenerators::new(move || conn_support::lock(&read).clone()),
        settings,
        _dir: dir,
    }
}

/// An agent provider for tests: answers `generate_text` with `answer`, or does not generate
/// text at all (`None`), and keeps the requests it got.
#[derive(Debug)]
pub struct AgentProvider {
    id: conn_contract::ProviderInstanceId,
    driver: &'static str,
    answer: Option<Value>,
    pub requests: Mutex<Vec<conn_provider::TextGenerationRequest>>,
}

impl AgentProvider {
    pub fn new(id: &str, driver: &'static str, answer: Option<Value>) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            driver,
            answer,
            requests: Mutex::default(),
        })
    }
}

impl conn_provider::Provider for AgentProvider {
    fn instance_id(&self) -> &conn_contract::ProviderInstanceId {
        &self.id
    }
    fn driver(&self) -> &str {
        self.driver
    }
    fn capabilities(
        &self,
    ) -> conn_provider::BoxFuture<
        '_,
        conn_provider::ProviderResult<conn_contract::ProviderCapabilities>,
    > {
        Box::pin(async { Err(conn_provider::ProviderError::SessionStopped) })
    }
    fn open_session(
        &self,
        _input: conn_provider::OpenSessionInput,
    ) -> conn_provider::BoxFuture<'_, conn_provider::ProviderResult<conn_provider::OpenedSession>>
    {
        Box::pin(async { Err(conn_provider::ProviderError::SessionStopped) })
    }
    fn generate_text(
        &self,
        request: conn_provider::TextGenerationRequest,
    ) -> conn_provider::BoxFuture<'_, conn_provider::ProviderResult<Value>> {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push(request);
        }
        let answer = self.answer.clone();
        Box::pin(async move {
            answer.ok_or(conn_provider::ProviderError::Unsupported {
                operation: "generate_text",
            })
        })
    }
}
