//! Graceful shutdown on Ctrl-C (local) or SIGTERM (Kubernetes, fly.io).

use tokio::sync::watch;

/// Completes when the process is asked to stop.
pub async fn signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %e, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

/// A cloneable shutdown notice, for processes that run more than one task
/// (user runs HTTP and the event consumer). Each task waits on its own clone,
/// so all stop taking work and drain in-flight requests on the same signal.
#[derive(Debug, Clone)]
pub struct Shutdown(watch::Receiver<bool>);

impl Shutdown {
    /// Starts listening for the OS signal. Call inside the Tokio runtime.
    pub fn on_signal() -> Self {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            signal().await;
            let _ = tx.send(true);
        });
        Self(rx)
    }

    /// A notice that is triggered by hand. Used in tests.
    pub fn manual() -> (watch::Sender<bool>, Self) {
        let (tx, rx) = watch::channel(false);
        (tx, Self(rx))
    }

    /// Completes once shutdown has been requested.
    pub async fn wait(mut self) {
        // An error means the sender is gone, which also means "stop".
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn wait_completes_when_triggered() {
        let (tx, shutdown) = Shutdown::manual();
        let waiter = tokio::spawn(shutdown.clone().wait());
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("wait should complete")
            .unwrap();
    }

    #[tokio::test]
    async fn wait_completes_when_sender_is_dropped() {
        let (tx, shutdown) = Shutdown::manual();
        drop(tx);
        tokio::time::timeout(Duration::from_secs(1), shutdown.wait())
            .await
            .expect("a dropped sender also means stop");
    }

    #[tokio::test]
    async fn wait_blocks_until_triggered() {
        let (_tx, shutdown) = Shutdown::manual();
        let res = tokio::time::timeout(Duration::from_millis(50), shutdown.wait()).await;
        assert!(res.is_err(), "must not complete before a stop request");
    }
}
