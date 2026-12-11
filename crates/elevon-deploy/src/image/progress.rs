use anyhow::Result;
use bollard::models::{BuildInfo, ErrorDetail, PushImageInfo};
use futures_util::StreamExt;
use tracing_indicatif::span_ext::IndicatifSpanExt;

pub fn print_success(message: &str) {
    tracing_indicatif::indicatif_println!();
    tracing_indicatif::indicatif_println!("  \x1b[32m✓\x1b[0m {message}");
}

pub trait DockerProgressEvent {
    fn stream_text(&self) -> Option<&str>;
    fn status_text(&self) -> Option<&str>;
    fn error_detail(&self) -> Option<&ErrorDetail>;
}

impl DockerProgressEvent for BuildInfo {
    fn stream_text(&self) -> Option<&str> {
        self.stream.as_deref()
    }

    fn status_text(&self) -> Option<&str> {
        self.status.as_deref()
    }

    fn error_detail(&self) -> Option<&ErrorDetail> {
        self.error_detail.as_ref()
    }
}

impl DockerProgressEvent for PushImageInfo {
    fn stream_text(&self) -> Option<&str> {
        None
    }

    fn status_text(&self) -> Option<&str> {
        self.status.as_deref()
    }

    fn error_detail(&self) -> Option<&ErrorDetail> {
        self.error_detail.as_ref()
    }
}

pub async fn drain_progress_stream<S, T, E>(mut stream: S, action: &str) -> anyhow::Result<()>
where
    S: StreamExt<Item = Result<T, E>> + Unpin,
    T: DockerProgressEvent,
    E: std::fmt::Display,
{
    while let Some(item) = stream.next().await {
        let info = item.map_err(|e| anyhow::anyhow!("{action} failed: {e}"))?;
        handle_stream(&info, action)?;
    }

    Ok(())
}

fn handle_stream(info: &impl DockerProgressEvent, action: &str) -> Result<()> {
    if let Some(err) = info.error_detail() {
        anyhow::bail!("{action} failed: {err:?}");
    }

    if let Some(s) = info.stream_text() {
        for line in s.lines() {
            let line = line.trim_end();
            if !line.is_empty() {
                tracing_indicatif::indicatif_println!("{line}");
            }
        }
    }

    let Some(status) = info.status_text() else {
        return Ok(());
    };

    tracing::Span::current().pb_set_message(status);

    Ok(())
}
