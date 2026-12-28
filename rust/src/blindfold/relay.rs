//! Copies bytes between two connections until one of them ends.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

use super::capture::WsCapture;

/// After one side ends, the last bytes of the other (a close frame, for one) have this long.
const GRACE: Duration = Duration::from_secs(5);

struct Activity {
    start: Instant,
    last: AtomicU64,
}

impl Activity {
    fn touch(&self) {
        self.last.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    async fn idle_for(&self, limit: Duration) {
        loop {
            let deadline = self.start + Duration::from_millis(self.last.load(Ordering::Relaxed)) + limit;
            if Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep_until(deadline).await;
        }
    }
}

/// `Err` when a side failed: both must be dropped at once.
async fn copy(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    activity: &Activity,
    seen: impl Fn(&[u8]),
) -> Result<(), ()> {
    let mut buffer = vec![0; 16 * 1024];
    loop {
        let n = match from.read(&mut buffer).await {
            Ok(n) => n,
            // A TLS peer that leaves without close_notify has ended its side.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => 0,
            Err(_) => return Err(()),
        };
        activity.touch();
        if n == 0 {
            let _ = to.shutdown().await;
            return Ok(());
        }
        seen(&buffer[..n]);
        to.write_all(&buffer[..n]).await.map_err(drop)?;
        to.flush().await.map_err(drop)?;
        activity.touch();
    }
}

async fn within(limit: Option<Duration>, activity: &Activity, work: impl Future<Output = Result<(), ()>>) -> Result<(), ()> {
    match limit {
        None => work.await,
        Some(limit) => tokio::select! {
            r = work => r,
            () = activity.idle_for(limit) => Err(()),
        },
    }
}

/// `idle` ends the relay when no byte moves either way for that long. A WebSocket passes `None`.
pub async fn run<C, S>(client: C, server: S, idle: Option<Duration>, capture: Option<Arc<WsCapture>>)
where
    C: AsyncRead + AsyncWrite,
    S: AsyncRead + AsyncWrite,
{
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, server_write) = tokio::io::split(server);
    let activity = Activity { start: Instant::now(), last: AtomicU64::new(0) };
    let tap = |from_client: bool| {
        let capture = capture.clone();
        move |bytes: &[u8]| {
            if let Some(c) = &capture {
                c.seen(from_client, bytes);
            }
        }
    };
    let _ = within(idle, &activity, async {
        let up = copy(client_read, server_write, &activity, tap(true));
        let down = copy(server_read, client_write, &activity, tap(false));
        tokio::pin!(up, down);
        // A tunnel keeps a half-open connection until it goes idle; the protocol inside is not ours.
        let rest = idle.unwrap_or(GRACE);
        tokio::select! {
            r = &mut up => { r?; tokio::time::timeout(rest, down).await.unwrap_or(Err(())) }
            r = &mut down => { r?; tokio::time::timeout(GRACE, up).await.unwrap_or(Err(())) }
        }
    })
    .await;
    if let Some(c) = &capture {
        c.flush();
    }
}
