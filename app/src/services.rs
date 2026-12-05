//! Process-wide services (what Tauri kept in managed state), reachable from any view through `cx`.

use std::sync::Arc;

use std::future::Future;

use gpui_kit::{App, Global};
use ops_core::Core;
use ops_ssh::Ctx;

pub struct Services {
    pub core: Core,
    pub ctx: Arc<Ctx>,
}

impl Global for Services {}

pub fn init(ctx: Arc<Ctx>, cx: &mut App) {
    let core = ctx.core.clone();
    cx.set_global(Services { core, ctx });
}

pub fn core(cx: &App) -> Core {
    cx.global::<Services>().core.clone()
}

pub fn ctx(cx: &App) -> Arc<Ctx> {
    cx.global::<Services>().ctx.clone()
}

/// Run blocking backend work off the UI and Tokio async worker threads.
pub fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> impl Future<Output = Result<T, String>> {
    let fut = ops_core::rt::run_blocking(f);
    async move { fut.await.and_then(|r| r) }
}
