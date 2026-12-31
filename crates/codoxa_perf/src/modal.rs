//! The details window: totals, a short history, and each process.

use gpui::{DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Subscription, Window, px};
use theme::ActiveTheme as _;
use ui::{ListItem, prelude::*};
use workspace::ModalView;

use crate::monitor::{PerfMonitor, ProcessSample, SAMPLE_INTERVAL, format_cpu, format_memory};

pub struct PerfModal {
    monitor: Entity<PerfMonitor>,
    focus_handle: FocusHandle,
    _observe: Subscription,
}

impl PerfModal {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let monitor = PerfMonitor::global(cx);
        monitor.update(cx, |monitor, _| monitor.watch(true));
        let observe = cx.observe(&monitor, |_, _, cx| cx.notify());
        let released = monitor.clone();
        cx.on_release(move |_, cx| released.update(cx, |monitor, _| monitor.watch(false)))
            .detach();
        Self {
            monitor,
            focus_handle: cx.focus_handle(),
            _observe: observe,
        }
    }
}

impl EventEmitter<DismissEvent> for PerfModal {}
impl ModalView for PerfModal {}

impl Focusable for PerfModal {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// A tiny bar chart: the last samples, scaled to the biggest.
fn history_bars(values: &[f64], color: gpui::Hsla) -> impl IntoElement {
    let top = values.iter().copied().fold(f64::MIN_POSITIVE, f64::max);
    h_flex()
        .h(px(32.))
        .gap(px(1.))
        .items_end()
        .children(values.iter().map(move |value| {
            let height = ((value / top) * 32.0).clamp(1.0, 32.0) as f32;
            div().w(px(4.)).h(px(height)).bg(color)
        }))
}

fn process_row(_index: usize, process: &ProcessSample, biggest: u64, cx: &gpui::App) -> ListItem {
    let share = if biggest == 0 {
        0.0
    } else {
        process.memory_bytes as f32 / biggest as f32
    };
    ListItem::new(("process", process.pid as usize)).child(
        v_flex()
            .w_full()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(process.label.clone()).truncate().flex_1())
                    .child(
                        Label::new(format!("pid {}", process.pid))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div().w(px(56.)).child(
                            Label::new(format_cpu(process.cpu_percent)).size(LabelSize::Small),
                        ),
                    )
                    .child(div().w(px(72.)).child(
                        Label::new(format_memory(process.memory_bytes)).size(LabelSize::Small),
                    )),
            )
            .child(
                div()
                    .h(px(3.))
                    .w(gpui::relative(share.clamp(0.0, 1.0)))
                    .bg(cx.theme().colors().text_accent.opacity(0.6)),
            ),
    )
}

impl Render for PerfModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let monitor = self.monitor.read(cx);
        let sample = monitor.latest().cloned();
        let cpu_history: Vec<f64> = monitor.history().map(|(cpu, _)| f64::from(*cpu)).collect();
        let memory_history: Vec<f64> = monitor
            .history()
            .map(|(_, memory)| *memory as f64)
            .collect();
        let accent = cx.theme().colors().text_accent;
        let biggest = sample
            .as_ref()
            .and_then(|sample| {
                sample
                    .processes
                    .iter()
                    .map(|process| process.memory_bytes)
                    .max()
            })
            .unwrap_or(0);

        v_flex()
            .key_context("PerformanceModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .elevation_3(cx)
            .w(rems(40.))
            .max_w(gpui::relative(0.95))
            .max_h(rems(32.))
            .p_4()
            .gap_3()
            .child(Headline::new("Performance").size(HeadlineSize::Small))
            .child(match &sample {
                None => Label::new("Measuring…")
                    .color(Color::Muted)
                    .into_any_element(),
                Some(sample) => h_flex()
                    .gap_6()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new("Processor")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(format_cpu(sample.cpu_percent)).size(LabelSize::Large),
                            )
                            .child(history_bars(&cpu_history, accent)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new(if cfg!(target_os = "linux") {
                                    "Memory (proportional)"
                                } else {
                                    "Memory (resident)"
                                })
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                            .child(
                                Label::new(format_memory(sample.memory_bytes))
                                    .size(LabelSize::Large),
                            )
                            .child(history_bars(&memory_history, accent)),
                    )
                    .into_any_element(),
            })
            .child(
                Label::new("Codoxa and everything it started")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                v_flex()
                    .id("performance-processes")
                    .gap_1()
                    .overflow_y_scroll()
                    .children(
                        sample
                            .iter()
                            .flat_map(|sample| sample.processes.iter())
                            .enumerate()
                            .map(|(index, process)| process_row(index, process, biggest, cx)),
                    ),
            )
            .child(
                Label::new(format!(
                    "Updated every {} s. Processor: 100% is all the cores Codoxa may use.",
                    SAMPLE_INTERVAL.as_secs()
                ))
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
    }
}
