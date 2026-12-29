//! LLM Switcher: the gateway and its TLS interceptor in one process.

/// `println!` ends the process when the log is on a full disk or its reader is gone. A lost line must not.
macro_rules! say {
    ($($line:tt)*) => {{ let _ = std::io::Write::write_fmt(&mut std::io::stdout(), format_args!("{}\n", format_args!($($line)*))); }};
}
macro_rules! warn {
    ($($line:tt)*) => {{ let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{}\n", format_args!($($line)*))); }};
}

pub mod args;
pub mod blindfold;
pub mod compaction;
pub mod config;
pub mod formats;
pub mod gateway;
pub mod js;
pub mod net;
pub mod proxy;
pub mod sse;
pub mod toolvocab;
pub mod wsframe;

/// Ends when somebody asks this process to stop.
pub async fn stop_signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
