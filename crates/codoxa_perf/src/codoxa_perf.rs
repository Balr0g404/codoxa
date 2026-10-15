//! Performance indicators built into Codoxa: the processor and memory the
//! editor and the programs it starts use, in the status bar, with a details
//! window per process.

mod indicator;
mod modal;
mod monitor;

use gpui::{App, actions};
use workspace::Workspace;

pub use indicator::PerfIndicator;
pub use modal::PerfModal;
pub use monitor::{PerfMonitor, ProcessSample, Sample, format_cpu, format_memory};

actions!(
    performance,
    [
        /// Shows what Codoxa and the programs it runs use, process by process.
        ToggleDetails
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ToggleDetails, window, cx| {
            workspace.toggle_modal(window, cx, PerfModal::new);
        });
    })
    .detach();
}
