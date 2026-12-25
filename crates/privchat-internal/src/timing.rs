use std::{io::Write, sync::OnceLock};
use tracing_appender::non_blocking::{NonBlocking, NonBlockingBuilder, WorkerGuard};

static OUTPUT: OnceLock<NonBlocking> = OnceLock::new();

/// Start once in main. Keep the guard for the lifetime of the process.
pub fn start() -> WorkerGuard {
    let (writer, guard) = writer(std::io::stderr());
    OUTPUT.set(writer).expect("duplicate timing writer");
    guard
}

fn writer(sink: impl Write + Send + 'static) -> (NonBlocking, WorkerGuard) {
    NonBlockingBuilder::default()
        .buffered_lines_limit(1024)
        .lossy(false)
        .thread_name("rpc-timing")
        .finish(sink)
}

pub fn enabled() -> bool {
    OUTPUT.get().is_some()
}

pub fn write(mut line: String) {
    line.push('\n');
    // One queue slot per whole diagnostic, including its newline.
    if let Some(out) = OUTPUT.get() {
        if out.clone().write_all(line.as_bytes()).is_ok() {
            return;
        }
    }
    let _ = std::io::stderr().write_all(line.as_bytes());
}

#[test]
fn bounded_writer_preserves_order_through_shutdown() {
    use std::sync::{Arc, Mutex};
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let (mut out, guard) = writer(sink.clone());
    let mut expected = Vec::new();
    for i in 0..2048 {
        let line = format!("sample {i}\n");
        out.write_all(line.as_bytes()).unwrap();
        expected.extend_from_slice(line.as_bytes());
    }
    drop(guard);
    assert_eq!(*sink.0.lock().unwrap(), expected);
}
