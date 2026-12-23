//! On-demand resident Bun JSON-RPC (NDJSON) worker with automatic idle hibernation.
//!
//! Multiplexes inline Markdown code-fence renders, background lifecycle hooks, and
//! smoke probes over a single `stdin` -> `stdout` pipe per plugin, shutting down the
//! child process automatically after 60 seconds of inactivity (`0 MB` idle footprint).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::platform::plugin_webview::{running, stop};

pub(super) const DEFAULT_IDLE_HIBERNATE: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;

type ReplyTx = mpsc::Sender<Result<Value, String>>;

struct PendingCall {
    sent_at: Instant,
    tx: ReplyTx,
}

struct SharedWorker {
    pending: Mutex<HashMap<u64, PendingCall>>,
    last_active: Mutex<Instant>,
}

struct LiveWorker {
    stdin: Arc<Mutex<Option<std::process::ChildStdin>>>,
    shared: Arc<SharedWorker>,
    next_id: AtomicU64,
    shutdown_tx: mpsc::Sender<()>,
}

pub(super) struct WorkerPool {
    inner: Mutex<Option<Arc<LiveWorker>>>,
    idle_timeout: Duration,
}

impl Default for WorkerPool {
    fn default() -> Self {
        Self::new(DEFAULT_IDLE_HIBERNATE)
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl WorkerPool {
    pub(super) fn new(idle_timeout: Duration) -> Self {
        Self {
            inner: Mutex::new(None),
            idle_timeout,
        }
    }

    pub(super) fn shutdown(&self) {
        if let Some(worker) = self.inner.lock().unwrap().take() {
            let _ = worker.stdin.lock().unwrap().take();
            let _ = worker.shutdown_tx.send(());
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn is_alive(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|w| w.stdin.lock().unwrap().is_some())
    }

    pub(super) fn call_async(
        &self,
        build_command: impl FnOnce() -> Result<ProcessCommand, String>,
        method: &str,
        params: Value,
    ) -> mpsc::Receiver<Result<Value, String>> {
        let (tx, rx) = mpsc::channel();
        let worker = match self.ensure_started(build_command) {
            Ok(w) => w,
            Err(err) => {
                let _ = tx.send(Err(err));
                return rx;
            }
        };
        let id = worker.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut pending = worker.shared.pending.lock().unwrap();
            *worker.shared.last_active.lock().unwrap() = Instant::now();
            pending.insert(
                id,
                PendingCall {
                    sent_at: Instant::now(),
                    tx: tx.clone(),
                },
            );
        }
        let mut line = serde_json::to_vec(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap_or_default();
        line.push(b'\n');

        let write_res = {
            let mut guard = worker.stdin.lock().unwrap();
            match guard.as_mut() {
                Some(stdin) => stdin.write_all(&line).and_then(|_| stdin.flush()),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "Worker hibernated",
                )),
            }
        };
        if let Err(err) = write_res {
            if let Some(call) = worker.shared.pending.lock().unwrap().remove(&id) {
                let _ = call
                    .tx
                    .send(Err(format!("Plugin worker write failed: {err}")));
            }
            self.shutdown();
        }
        rx
    }

    pub(super) fn call_blocking(
        &self,
        build_command: impl FnOnce() -> Result<ProcessCommand, String>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let rx = self.call_async(build_command, method, params);
        rx.recv_timeout(timeout).map_err(|_| {
            format!(
                "Plugin worker `{method}` timed out after {}s",
                timeout.as_secs()
            )
        })?
    }

    fn ensure_started(
        &self,
        build_command: impl FnOnce() -> Result<ProcessCommand, String>,
    ) -> Result<Arc<LiveWorker>, String> {
        let mut slot = self.inner.lock().unwrap();
        if let Some(existing) = slot.as_ref() {
            if existing.stdin.lock().unwrap().is_some() {
                return Ok(Arc::clone(existing));
            }
        }
        *slot = None;

        let mut command = build_command()?;
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn plugin worker: {e}"))?;

        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| String::from("Plugin worker stdout unavailable"))?;
        let shared = Arc::new(SharedWorker {
            pending: Mutex::new(HashMap::new()),
            last_active: Mutex::new(Instant::now()),
        });
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

        let reader_shared = Arc::clone(&shared);
        let reader_stdin = Arc::clone(&stdin);
        std::thread::Builder::new()
            .name("muqun-plugin-worker-rx".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut buf = Vec::with_capacity(8192);
                loop {
                    buf.clear();
                    if buf.capacity() > 65_536 {
                        buf.shrink_to(65_536);
                    }
                    let read = (&mut reader)
                        .take((MAX_LINE_BYTES + 1) as u64)
                        .read_until(b'\n', &mut buf);
                    match read {
                        Ok(0) | Err(_) => break,
                        Ok(_) if buf.len() > MAX_LINE_BYTES => {
                            fail_all(&reader_shared, "Plugin worker response exceeded 2 MiB");
                            break;
                        }
                        Ok(_) => {
                            let Ok(frame) = serde_json::from_slice::<Value>(&buf) else {
                                continue;
                            };
                            let Some(id) = frame.get("id").and_then(Value::as_u64) else {
                                continue;
                            };
                            let entry = reader_shared.pending.lock().unwrap().remove(&id);
                            *reader_shared.last_active.lock().unwrap() = Instant::now();
                            if let Some(call) = entry {
                                if frame.get("ok").and_then(Value::as_bool) == Some(true) {
                                    let _ = call.tx.send(Ok(frame
                                        .get("result")
                                        .cloned()
                                        .unwrap_or(Value::Null)));
                                } else {
                                    let err = frame
                                        .get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("Plugin worker error")
                                        .to_owned();
                                    let _ = call.tx.send(Err(err));
                                }
                            }
                        }
                    }
                }
                let _ = reader_stdin.lock().unwrap().take();
                fail_all(&reader_shared, "Plugin worker exited");
            })
            .map_err(|e| format!("Failed to start plugin worker reader: {e}"))?;

        let sup_shared = Arc::clone(&shared);
        let sup_stdin = Arc::clone(&stdin);
        let idle_timeout = self.idle_timeout;
        std::thread::Builder::new()
            .name("muqun-plugin-worker-sup".into())
            .spawn(move || {
                loop {
                    let has_pending = !sup_shared.pending.lock().unwrap().is_empty();
                    let wait = if has_pending {
                        Duration::from_millis(150)
                    } else {
                        Duration::from_millis(500).min(idle_timeout)
                    };
                    if !matches!(
                        shutdown_rx.recv_timeout(wait),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                    if !running(&mut child) {
                        break;
                    }
                    let now = Instant::now();
                    let mut timed_out = Vec::new();
                    let in_flight = {
                        let mut pending = sup_shared.pending.lock().unwrap();
                        pending.retain(|_, call| {
                            if now.duration_since(call.sent_at) >= REQUEST_TIMEOUT {
                                timed_out.push(call.tx.clone());
                                false
                            } else {
                                true
                            }
                        });
                        pending.len()
                    };
                    for tx in timed_out {
                        let _ = tx.send(Err("Plugin worker request timed out".into()));
                    }
                    if in_flight == 0
                        && now.duration_since(*sup_shared.last_active.lock().unwrap())
                            >= idle_timeout
                    {
                        break;
                    }
                }
                let _ = sup_stdin.lock().unwrap().take();
                fail_all(&sup_shared, "Plugin worker stopped");
                stop(child);
            })
            .map_err(|e| format!("Failed to start plugin worker supervisor: {e}"))?;

        let live = Arc::new(LiveWorker {
            stdin,
            shared,
            next_id: AtomicU64::new(1),
            shutdown_tx,
        });
        *slot = Some(Arc::clone(&live));
        Ok(live)
    }
}

fn fail_all(shared: &SharedWorker, message: &str) {
    let drained: Vec<_> = shared
        .pending
        .lock()
        .unwrap()
        .drain()
        .map(|(_, c)| c.tx)
        .collect();
    for tx in drained {
        let _ = tx.send(Err(message.to_owned()));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn worker_multiplexes_requests_hibernates_when_idle_and_wakes_again_on_demand() {
        let pool = WorkerPool::new(Duration::from_millis(220));
        let make_cmd = || {
            let mut cmd = ProcessCommand::new("python3");
            cmd.args([
                "-u",
                "-c",
                "import sys, json\nfor line in sys.stdin:\n  m = json.loads(line)\n  print(json.dumps({'id': m['id'], 'ok': True, 'result': {'echo': m['params']}}), flush=True)\n",
            ]);
            Ok(cmd)
        };

        let first = pool
            .call_blocking(
                make_cmd,
                "fence",
                json!({"code": "A-->B"}),
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(first["echo"]["code"], "A-->B");
        assert!(pool.is_alive());

        // Wait past idle timeout -> child process automatically hibernates.
        std::thread::sleep(Duration::from_millis(450));
        assert!(!pool.is_alive(), "worker must hibernate after idle window");

        // Next request transparently wakes a fresh worker.
        let second = pool
            .call_blocking(
                make_cmd,
                "fence",
                json!({"code": "C-->D"}),
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(second["echo"]["code"], "C-->D");
        assert!(pool.is_alive());
    }
}
