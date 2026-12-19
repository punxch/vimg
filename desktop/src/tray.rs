use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use crate::{
    Action,
    supervisor::{Link, State},
    wire::Phase,
};

pub(crate) fn processing(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::Running | Phase::Probing | Phase::Cancelling | Phase::Rerun
    )
}

pub struct Tray {
    icon: TrayIcon,
    menu: Menu,
    status: MenuItem,
    queue: MenuItem,
    show: MenuItem,
    pause: MenuItem,
    intake: MenuItem,
    restart: MenuItem,
    quit: MenuItem,
    tooltip: String,
}

impl Tray {
    pub fn new() -> anyhow::Result<Self> {
        let png = include_bytes!(concat!(env!("OUT_DIR"), "/gridthumb.png"));
        let pixels = image::load_from_memory(png)?.into_rgba8();
        let (width, height) = pixels.dimensions();
        let icon = Icon::from_rgba(pixels.into_raw(), width, height)?;

        let show = MenuItem::new("打开控制面板", true, None);
        let status = MenuItem::new("DDS 启动中", false, None);
        let queue = MenuItem::new("等待队列更新", false, None);
        let pause = MenuItem::new("暂停调度", true, None);
        let intake = MenuItem::new("停止接收新任务", true, None);
        let restart = MenuItem::new("重启服务并清空队列", true, None);
        let quit = MenuItem::new("退出 Gridthumb", true, None);
        let menu = Menu::with_items(&[
            &show,
            &PredefinedMenuItem::separator(),
            &status,
            &queue,
            &PredefinedMenuItem::separator(),
            &pause,
            &intake,
            &restart,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let icon = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("Gridthumb")
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .build()?;

        Ok(Self {
            icon,
            menu,
            status,
            queue,
            show,
            pause,
            intake,
            restart,
            quit,
            tooltip: String::new(),
        })
    }

    pub fn menu(&self) -> Menu {
        self.menu.clone()
    }

    pub fn sync(&mut self, state: &State) {
        let snapshot = &state.snapshot;
        let service = match state.link {
            Link::Starting => "DDS 启动中",
            Link::Connected if snapshot.error.is_some() => "DDS 异常",
            Link::Connected if !snapshot.listening => "DDS 未监听",
            Link::Connected => "DDS 在线",
            Link::Stopping => "DDS 停止中",
            Link::Offline(_) => "DDS 离线",
            Link::Exited => "DDS 已停止",
        };
        let (dispatch, pause) = if snapshot.paused {
            ("调度已暂停", "恢复调度")
        } else {
            ("调度已开启", "暂停调度")
        };
        let (receiving, intake) = if snapshot.accepting {
            ("接收已开启", "停止接收新任务")
        } else {
            ("接收已关闭", "开始接收新任务")
        };
        let active = snapshot
            .jobs
            .iter()
            .filter(|job| processing(job.phase))
            .count();
        let queued = snapshot.jobs.len() - active;
        let status = format!("{service} · {dispatch} · {receiving}");
        let queue = format!("处理中 {active} · 排队中 {queued}");
        let tooltip = format!("Gridthumb · {status}\n{queue}");
        if self.tooltip == tooltip {
            return;
        }
        self.status.set_text(status);
        self.queue.set_text(queue);
        self.pause.set_text(pause);
        self.intake.set_text(intake);
        if self.icon.set_tooltip(Some(&tooltip)).is_ok() {
            self.tooltip = tooltip;
        } else {
            self.tooltip.clear();
        }
    }

    fn menu_action(&self, event: MenuEvent) -> Option<Action> {
        [
            (&self.show, Action::Show),
            (&self.pause, Action::Pause),
            (&self.intake, Action::Intake),
            (&self.restart, Action::Restart),
            (&self.quit, Action::Quit),
        ]
        .into_iter()
        .find(|(item, _)| item.id() == event.id())
        .map(|(_, action)| action)
    }

    fn icon_action(&self, event: TrayIconEvent) -> Option<Action> {
        matches!(
            event,
            TrayIconEvent::Click {
                ref id,
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } if id == self.icon.id()
        )
        .then_some(Action::Show)
    }

    pub fn poll(&self) -> Option<Action> {
        MenuEvent::receiver()
            .try_iter()
            .find_map(|event| self.menu_action(event))
            .or_else(|| {
                TrayIconEvent::receiver()
                    .try_iter()
                    .find_map(|event| self.icon_action(event))
            })
    }
}

pub fn open_menu(menu: Menu, window: &gpui_kit::Window, cx: &mut gpui_kit::App) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use tray_icon::menu::ContextMenu;
    let owner = window.window_handle();
    // Native menus pump messages recursively. Leave GPUI's event callback
    // before entering the menu loop so those messages can borrow App.
    cx.spawn(async move |cx| {
        let Ok(Some(raw)) = owner.update(cx, |_, window, _| {
            HasWindowHandle::window_handle(window)
                .ok()
                .map(|h| h.as_raw())
        }) else {
            return;
        };
        // No yield between checking the live window and opening its menu
        // on the same UI thread.
        unsafe {
            match raw {
                #[cfg(windows)]
                RawWindowHandle::Win32(raw) => {
                    menu.show_context_menu_for_hwnd(raw.hwnd.get(), None);
                }
                #[cfg(target_os = "macos")]
                RawWindowHandle::AppKit(raw) => {
                    menu.show_context_menu_for_nsview(raw.ns_view.as_ptr(), None);
                }
                _ => {}
            }
        }
    })
    .detach();
}
