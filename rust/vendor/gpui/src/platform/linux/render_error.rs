use crate::ForegroundExecutor;
use ashpd::desktop::notification::{Notification, NotificationProxy, Priority};

pub(super) struct RenderError {
    window_id: u32,
    pending: bool,
}

impl RenderError {
    pub(super) fn new(window_id: u32) -> Self {
        Self {
            window_id,
            pending: false,
        }
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending
    }

    pub(super) fn clear(&mut self) {
        self.pending = false;
    }

    pub(super) fn handle(
        &mut self,
        result: anyhow::Result<()>,
        executor: &ForegroundExecutor,
    ) -> bool {
        match result {
            Ok(()) => true,
            Err(error) => {
                // Drawing may continue to be requested while the surface is unavailable.
                // Report the failure once, without turning those requests into retries.
                if !self.pending {
                    log::error!("GPU rendering failed: {error:#}");
                    let id = format!("gpui-render-error-{}-{}", std::process::id(), self.window_id);
                    let body = format!(
                        "{error:#}\nThe application is still running. Free GPU resources, then resize this window to retry."
                    );
                    executor
                        .spawn(async move {
                            let result = async {
                                NotificationProxy::new()
                                    .await?
                                    .add_notification(
                                        &id,
                                        Notification::new("GPU rendering failed")
                                            .body(body.as_str())
                                            .priority(Priority::High),
                                    )
                                    .await
                            }
                            .await;
                            if let Err(error) = result {
                                log::error!("Could not display rendering failure: {error}");
                            }
                        })
                        .detach();
                }
                self.pending = true;
                false
            }
        }
    }
}
