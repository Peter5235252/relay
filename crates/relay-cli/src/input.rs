//! Cancellation-safe line input from stdin.
//!
//! A blocking `read_line` cannot be interrupted, so awaiting it directly
//! would make Ctrl-C unable to cut a prompt short. Instead one dedicated
//! thread performs the blocking reads on request and hands each line to async
//! code through a channel. Awaiting [`read_line`] can therefore be abandoned
//! (for example by `select!` against Ctrl-C) without losing input: a read that
//! is still outstanding is reused by the next call, so the next line the user
//! types is delivered to the next prompt.

use std::io::BufRead as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use tokio::sync::Mutex;
use tokio::sync::mpsc as async_mpsc;

type Line = Result<Option<String>, String>;

struct Reader {
    request: mpsc::Sender<()>,
    lines: Mutex<async_mpsc::UnboundedReceiver<Line>>,
    outstanding: AtomicBool,
}

fn reader() -> &'static Reader {
    static READER: OnceLock<Reader> = OnceLock::new();
    READER.get_or_init(|| {
        let (request, requests) = mpsc::channel::<()>();
        let (sender, lines) = async_mpsc::unbounded_channel::<Line>();
        std::thread::Builder::new()
            .name("relay-stdin".to_owned())
            .spawn(move || {
                while requests.recv().is_ok() {
                    let mut line = String::new();
                    let result = match std::io::stdin().lock().read_line(&mut line) {
                        Ok(0) => Ok(None),
                        Ok(_) => Ok(Some(line)),
                        Err(error) => Err(error.to_string()),
                    };
                    if sender.send(result).is_err() {
                        break;
                    }
                }
            })
            .ok();
        Reader {
            request,
            lines: Mutex::new(lines),
            outstanding: AtomicBool::new(false),
        }
    })
}

/// Read one line (including its terminator). `None` means end of input.
///
/// Cancel-safe: dropping the future never loses a line.
pub async fn read_line() -> Result<Option<String>, String> {
    let reader = reader();
    if !reader.outstanding.swap(true, Ordering::SeqCst) && reader.request.send(()).is_err() {
        reader.outstanding.store(false, Ordering::SeqCst);
        return Err("stdin reader is unavailable".to_owned());
    }
    let mut lines = reader.lines.lock().await;
    let result = lines.recv().await;
    reader.outstanding.store(false, Ordering::SeqCst);
    result.unwrap_or_else(|| Err("stdin reader stopped".to_owned()))
}
