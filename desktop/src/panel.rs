use crate::{
    Action, ICON, Model,
    supervisor::{Link, State},
    tray::processing,
    wire::{Phase, Row},
};
use gpui_kit::{
    Context, FontWeight, Image, ImageFormat, Window,
    component::{
        Disableable, Icon, Side, Sizable,
        button::{Button, ButtonVariants},
        switch::Switch,
    },
    div, img,
    prelude::*,
    px, rgb, svg,
};
use std::{path::Path, sync::Arc};

const INK: u32 = 0x182338;
const MUTED: u32 = 0x667389;
const BORDER: u32 = 0xe3e8f0;
const BLUE: u32 = 0x425bdf;
const GREEN: u32 = 0x098363;
const AMBER: u32 = 0x9d5f0c;
const RED: u32 = 0xc3414d;
const WHITE: u32 = 0xffffff;

pub(super) struct Panel {
    model: Model,
    history: bool,
    logo: Arc<Image>,
    queue: Arc<Image>,
}

fn glyph(name: &str, side: f32, color: u32) -> impl IntoElement {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(px(side))
        .text_color(rgb(color))
}

fn badge(text: &'static str, fg: u32, bg: u32) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(10.))
        .h(px(24.))
        .rounded_full()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .child(div().size(px(6.)).rounded_full().bg(rgb(fg)))
        .child(text)
}

fn phase_label(phase: Phase) -> (&'static str, u32, u32) {
    match phase {
        Phase::Queued => ("排队中", MUTED, 0xf0f3f8),
        Phase::Running => ("处理中", BLUE, 0xeef1ff),
        Phase::Probing => ("检查中", BLUE, 0xeef1ff),
        Phase::Cancelling => ("正在取消", AMBER, 0xfff6e0),
        Phase::Rerun => ("等待重试", AMBER, 0xfff6e0),
        Phase::Completed => ("已完成", GREEN, 0xe4f7f0),
        Phase::Cached => ("缓存命中", GREEN, 0xe4f7f0),
        Phase::Failed => ("失败", RED, 0xffeff1),
        Phase::Cancelled => ("已取消", MUTED, 0xf0f3f8),
    }
}

fn link_label(state: &State) -> (&'static str, u32, u32) {
    match state.link {
        Link::Starting => ("启动中", BLUE, 0xeef1ff),
        Link::Offline(_) | Link::Exited => ("离线", RED, 0xffeff1),
        Link::Stopping => ("正在停止", AMBER, 0xfff6e0),
        Link::Connected if !state.snapshot.listening => ("重新连接中", AMBER, 0xfff6e0),
        Link::Connected if state.snapshot.paused => ("已暂停", AMBER, 0xfff6e0),
        Link::Connected => ("运行中", GREEN, 0xe3f8ef),
    }
}

fn metric(icon: &str, title: &'static str, value: u64, fg: u32, bg: u32) -> impl IntoElement {
    div()
        .flex()
        .flex_1()
        .justify_center()
        .flex_col()
        .px(px(22.))
        .gap(px(9.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(26.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(7.))
                        .bg(rgb(bg))
                        .child(glyph(icon, 16., fg)),
                )
                .child(div().text_color(rgb(MUTED)).text_size(px(13.)).child(title)),
        )
        .child(
            div()
                .text_size(px(29.))
                .line_height(px(32.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(value.to_string()),
        )
}

fn divider() -> impl IntoElement {
    div().w(px(1.)).h(px(62.)).bg(rgb(BORDER))
}

fn elapsed(value: Option<u64>) -> String {
    match value {
        None => "—".into(),
        Some(ms) if ms < 1000 => format!("{ms} ms"),
        Some(ms) if ms < 60000 => format!("{:.1} s", ms as f64 / 1000.),
        Some(ms) => format!("{} m {} s", ms / 60000, ms / 1000 % 60),
    }
}

fn job(row: &Row) -> impl IntoElement {
    let file = Path::new(&row.file);
    let name = file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&row.file)
        .to_owned();
    let detail = row
        .detail
        .clone()
        .unwrap_or_else(|| file.parent().unwrap_or(file).to_string_lossy().into_owned());
    let (text, fg, bg) = phase_label(row.phase);
    div()
        .h(px(64.))
        .flex_none()
        .border_b_1()
        .border_color(rgb(0xeff2f6))
        .flex()
        .items_center()
        .px(px(20.))
        .gap(px(12.))
        .hover(|s| s.bg(rgb(0xf8faff)))
        .child(
            div()
                .flex_none()
                .size(px(34.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(0xf0f3ff))
                .child(glyph("film", 18., BLUE)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().truncate().font_weight(FontWeight::MEDIUM).child(name))
                .child(
                    div()
                        .text_color(rgb(if row.phase == Phase::Failed {
                            RED
                        } else {
                            MUTED
                        }))
                        .text_size(px(12.))
                        .truncate()
                        .child(detail),
                ),
        )
        .child(
            div()
                .w(px(112.))
                .flex_none()
                .flex()
                .child(badge(text, fg, bg)),
        )
        .child(
            div()
                .w(px(88.))
                .flex_none()
                .text_right()
                .text_color(rgb(MUTED))
                .child(elapsed(row.elapsed_ms)),
        )
}

impl Panel {
    pub(super) fn new(model: Model) -> Self {
        Self {
            model,
            history: false,
            logo: Arc::new(Image::from_bytes(ImageFormat::Png, ICON.to_vec())),
            queue: Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                include_bytes!("../assets/queue.svg").to_vec(),
            )),
        }
    }

    fn button(
        &self,
        id: &'static str,
        title: &'static str,
        icon: &'static str,
        action: Action,
    ) -> Button {
        let model = self.model.clone();
        Button::new(id)
            .label(title)
            .icon(Icon::empty().path(format!("icons/{icon}.svg")))
            .rounded(px(8.))
            .on_click(move |_, _, _| model.send(action))
    }

    fn header(&self, s: &State) -> impl IntoElement {
        let (label, fg, bg) = link_label(s);
        let paused = s.snapshot.paused;
        let disabled = matches!(s.link, Link::Starting | Link::Stopping | Link::Exited);
        let model = self.model.clone();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .h(px(86.))
            .child(img(self.logo.clone()).size(px(42.)).flex_none())
            .child(
                div()
                    .text_size(px(23.))
                    .font_weight(FontWeight::BOLD)
                    .child("Gridthumb"),
            )
            .child(badge(label, fg, bg))
            .child(div().flex_1())
            .child(
                Switch::new("intake")
                    .label("接收任务")
                    .label_side(Side::Left)
                    .disabled(disabled)
                    .checked(s.snapshot.accepting)
                    .color(rgb(BLUE))
                    .tooltip("关闭后不接收新任务，已接收的任务不受影响")
                    .on_change(move |_, _, _| model.send(Action::Intake)),
            )
            .child(div().h(px(22.)).w(px(1.)).mx(px(5.)).bg(rgb(0xd7dfeb)))
            .child(
                self.button(
                    "pause",
                    if paused {
                        "恢复调度"
                    } else {
                        "暂停调度"
                    },
                    if paused { "play" } else { "pause" },
                    Action::Pause,
                )
                .tooltip(if paused {
                    "继续处理等待中的任务"
                } else {
                    "当前任务继续完成，暂停启动新任务"
                })
                .primary()
                .disabled(disabled),
            )
            .child(
                self.button(
                    "restart",
                    if matches!(s.link, Link::Offline(_)) {
                        "重试"
                    } else {
                        "重启"
                    },
                    "refresh-cw",
                    Action::Restart,
                )
                .tooltip("重启 Gridthumb 预览服务")
                .disabled(disabled),
            )
    }

    fn tab(&self, history: bool, count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.history == history;
        div()
            .id(if history { "recent" } else { "queue" })
            .flex()
            .items_center()
            .h_full()
            .cursor_pointer()
            .gap(px(8.))
            .border_b_2()
            .border_color(rgb(if active { BLUE } else { WHITE }))
            .text_color(rgb(if active { BLUE } else { MUTED }))
            .font_weight(FontWeight::MEDIUM)
            .hover(|s| s.text_color(rgb(BLUE)))
            .child(if history {
                "最近记录"
            } else {
                "任务队列"
            })
            .child(
                div()
                    .rounded_full()
                    .text_size(px(12.))
                    .px(px(7.))
                    .bg(rgb(if active { 0xeef1ff } else { 0xf1f4f8 }))
                    .child(count.to_string()),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.history = history;
                cx.notify()
            }))
    }

    fn empty(&self, s: &State) -> impl IntoElement {
        let (title, explanation) = if self.history {
            ("暂无处理记录", "处理完成后，这里会显示最近 20 条记录。")
        } else if matches!(s.link, Link::Offline(_)) {
            (
                "服务未连接",
                "检查 gridthumb 和 ya 的路径后，点击右上角重试。",
            )
        } else if !s.snapshot.accepting {
            ("已停止接收任务", "打开「接收任务」即可接收新的预览请求。")
        } else if s.snapshot.paused {
            ("调度已暂停", "可以继续接收任务，恢复调度后开始处理。")
        } else {
            ("队列为空", "在 Yazi 中预览视频，任务会显示在这里。")
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .justify_center()
            .items_center()
            .pb(px(10.))
            .gap(px(6.))
            .child(img(self.queue.clone()).w(px(128.)).h(px(83.)))
            .child(
                div()
                    .mt(px(6.))
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(MUTED))
                    .child(explanation),
            )
    }

    fn rows(&self, list: &[Row]) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .h(px(36.))
                    .px(px(20.))
                    .bg(rgb(0xf9fafc))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(div().flex_1().child("视频文件"))
                    .child(div().w(px(112.)).child("状态"))
                    .child(div().w(px(88.)).text_right().child("耗时")),
            )
            .child(
                div()
                    .id(if self.history {
                        "history-rows"
                    } else {
                        "queue-rows"
                    })
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(list.iter().map(job)),
            )
    }
}

impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.model.current.borrow();
        let s = &state.snapshot;
        let running = s.jobs.iter().filter(|j| processing(j.phase)).count();
        let list = if self.history { &s.recent } else { &s.jobs };
        let message = match &state.link {
            Link::Offline(error) => Some(error.as_str()),
            _ => s.error.as_deref().map(|text| {
                if text == "ya sub disconnected, retrying" {
                    "Yazi 监听器已断开，正在重新连接。"
                } else {
                    text
                }
            }),
        };
        let mut content = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0xf4f6fa))
            .px(px(26.))
            .text_size(px(14.))
            .text_color(rgb(INK))
            .child(self.header(&state))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .h(px(111.))
                    .bg(rgb(WHITE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded(px(13.))
                    .child(metric("activity", "处理中", running as u64, BLUE, 0xeef1ff))
                    .child(divider())
                    .child(metric(
                        "clock",
                        "排队中",
                        (s.jobs.len() - running) as u64,
                        AMBER,
                        0xfff4de,
                    ))
                    .child(divider())
                    .child(metric(
                        "circle-check",
                        "已完成",
                        s.completed,
                        GREEN,
                        0xe5f8f1,
                    ))
                    .child(divider())
                    .child(metric("circle-alert", "失败", s.failed, RED, 0xffecee)),
            );
        if let Some(action) = self.model.confirm.get() {
            let restart = action == Action::Restart;
            let label = if restart { "重启" } else { "退出" };
            content = content.child(
                div()
                    .mt(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(9.))
                    .border_1()
                    .border_color(rgb(0xf1d9a7))
                    .rounded(px(9.))
                    .bg(rgb(0xfff8e9))
                    .child(div().flex_1().child(format!(
                        "{label}会停止服务并清除队列中的 {} 个任务。",
                        s.jobs.len()
                    )))
                    .child(self.button("dismiss", "取消", "x", Action::Dismiss))
                    .child(
                        self.button("confirm", label, "check", Action::Confirm)
                            .danger(),
                    ),
            );
        } else if let Some(text) = message {
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .mt(px(12.))
                    .px(px(14.))
                    .py(px(9.))
                    .gap(px(8.))
                    .rounded(px(9.))
                    .text_size(px(13.))
                    .text_color(rgb(RED))
                    .bg(rgb(0xffeaee))
                    .child(glyph("circle-alert", 16., RED))
                    .child(div().flex_1().min_w_0().truncate().child(text.to_owned())),
            );
        }
        let status = match state.link {
            Link::Starting => "正在启动服务",
            Link::Stopping => "正在停止服务",
            Link::Connected if s.listening => "Yazi DDS 已连接",
            Link::Connected => "等待 Yazi DDS",
            _ => "Yazi DDS 未连接",
        };
        let mut box_view = div()
            .mt(px(16.))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(rgb(WHITE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(13.))
            .overflow_hidden()
            .child(
                div()
                    .h(px(54.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(26.))
                    .px(px(20.))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(self.tab(false, s.jobs.len(), cx))
                    .child(self.tab(true, s.recent.len(), cx))
                    .child(div().flex_1())
                    .child(div().text_size(px(12.)).text_color(rgb(MUTED)).child(
                        if self.history {
                            "最近 20 条".to_owned()
                        } else if s.capacity == 0 {
                            "".to_owned()
                        } else {
                            format!("容量  {} / {}", s.jobs.len(), s.capacity)
                        },
                    )),
            );
        if list.is_empty() {
            box_view = box_view.child(self.empty(&state));
        } else {
            box_view = box_view.child(self.rows(list));
        }
        let mut footer = div()
            .h(px(46.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(7.))
            .text_size(px(12.))
            .text_color(rgb(MUTED))
            .child(glyph("server", 15., MUTED))
            .child(status);
        if s.workers > 0 {
            footer = footer.child(format!(" ·  并发 {}", s.workers));
        }
        if let Some(pid) = state.pid {
            footer = footer.child(format!(" ·  PID {pid}"));
        }
        footer = footer.child(div().flex_1());
        if let Some(menu) = self.model.tray_menu.clone() {
            footer = footer
                .child(
                    self.button("hide", "收起到托盘", "panel-bottom", Action::Hide)
                        .ghost()
                        .small(),
                )
                .child(
                    Button::new("tray-menu")
                        .ghost()
                        .small()
                        .icon(Icon::empty().path("icons/ellipsis.svg"))
                        .tooltip("托盘菜单")
                        .on_click(move |_, window, cx| {
                            crate::tray::open_menu(menu.clone(), window, cx)
                        }),
                );
        } else {
            footer = footer.child("托盘不可用，关闭窗口将退出");
        }
        footer = footer.child(
            self.button("quit", "退出", "power", Action::Quit)
                .ghost()
                .small(),
        );
        content.child(box_view).child(footer)
    }
}
