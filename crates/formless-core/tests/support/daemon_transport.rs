use formless_core::Paths;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

/// Wait for the production daemon endpoint of this fixture's profile.
pub async fn connect(paths: &Paths) -> impl AsyncRead + AsyncWrite + Unpin {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            #[cfg(unix)]
            let result = tokio::net::UnixStream::connect(paths.socket_path()).await;
            #[cfg(windows)]
            let result =
                tokio::net::windows::named_pipe::ClientOptions::new().open(paths.pipe_name());
            if let Ok(stream) = result {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("daemon transport did not become available")
}
