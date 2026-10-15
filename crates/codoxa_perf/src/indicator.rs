//! The status bar button: processor and memory in a few characters.

use gpui::{App, Context, Entity, Subscription, Window};
use settings::Settings as _;
use ui::{Tooltip, prelude::*};
use workspace::{HideStatusItem, StatusBarSettings, StatusItemView, item::ItemHandle};

use crate::ToggleDetails;
use crate::monitor::{PerfMonitor, format_cpu, format_memory};

pub struct PerfIndicator {
    monitor: Entity<PerfMonitor>,
    _observe: Subscription,
}

impl PerfIndicator {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let monitor = PerfMonitor::global(cx);
        let observe = cx.observe(&monitor, |_, _, cx| cx.notify());
        Self {
            monitor,
            _observe: observe,
        }
    }
}

impl Render for PerfIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !StatusBarSettings::get_global(cx).performance_button {
            return div();
        }
        let Some(sample) = self.monitor.read(cx).latest().cloned() else {
            return div();
        };
        let text = format!(
            "CPU {} · RAM {}",
            format_cpu(sample.cpu_percent),
            format_memory(sample.memory_bytes)
        );
        div().min_w(rems(11.)).child(
            Button::new("performance-indicator", text)
                .label_size(LabelSize::Small)
                .tab_index(0isize)
                .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleDetails), cx))
                .tooltip(|_window, cx| {
                    Tooltip::for_action(
                        "Codoxa performance: the editor and what it runs",
                        &ToggleDetails,
                        cx,
                    )
                }),
        )
    }
}

impl StatusItemView for PerfIndicator {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .performance_button = Some(false);
        }))
    }
}
