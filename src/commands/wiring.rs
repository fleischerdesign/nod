//! CLI-side presentation wrapper over the engine composition root.
//!
//! The actual adapter wiring lives in `nod-engine::wiring`; this module keeps
//! the CLI's stream-sink binding (which needs presentation output options) and
//! re-exports the engine helpers for existing command call sites.

use std::sync::Arc;

use nod_application::context::AppContext;
use nod_domain::ports::events::EventSink;

use crate::commands::output::{OutputOptions, OutputStreamSink};

pub use nod_engine::wiring::*;

/// Binds the CLI stream sink for `--json-stream` operations.
pub fn with_stream_sink(ctx: AppContext, output: &OutputOptions) -> AppContext {
    if output.is_json_stream() {
        ctx.with_event_sink(Arc::new(OutputStreamSink::new()) as Arc<dyn EventSink>)
    } else {
        ctx
    }
}
