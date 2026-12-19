#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod panel;
mod supervisor;
mod tray;
#[path = "../../src/command/serve/wire.rs"]
mod wire;

use anyhow::{Context, Result};
use gpui_kit::{
    App, AppContext, QuitMode, TitlebarOptions, WindowBounds, WindowOptions,
    component::{Theme, ThemeMode},
    px, size,
};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, mpsc},
    time::Duration,
};
use supervisor::{Intent, Link, State, Supervisor};

const ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/gridthumb.png"));

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Show,
    Hide,
    Pause,
    Intake,
    Restart,
    Quit,
    Confirm,
    Dismiss,
}

struct Options {
    cli: PathBuf,
    ya: PathBuf,
    jobs: u8,
    tray_only: bool,
}

impl Options {
    fn read() -> Result<Self> {
        let exe = std::env::current_exe()?;
        let parent = exe.parent().context("无法确定程序目录")?;
        let mut opts = Self {
            cli: parent.join(format!("gridthumb{}", std::env::consts::EXE_SUFFIX)),
            ya: Path::new("ya").into(),
            jobs: 1,
            tray_only: false,
        };
        let mut args = std::env::args_os().skip(1);
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--gridthumb") => {
                    opts.cli = args.next().context("--gridthumb 缺少路径")?.into()
                }
                Some("--ya") => opts.ya = args.next().context("--ya 缺少路径")?.into(),
                Some("--jobs" | "-j") => {
                    opts.jobs = args
                        .next()
                        .and_then(|n| n.to_str()?.parse().ok())
                        .filter(|n| (1..=10).contains(n))
                        .context("并发数应为 1 到 10")?;
                }
                Some("--tray") => opts.tray_only = true,
                _ => anyhow::bail!(
                    "用法  gridthumb-desktop [--tray] [--gridthumb PATH] [--ya PATH] [--jobs 1..10]"
                ),
            }
        }
        Ok(opts)
    }
}

#[derive(Clone)]
struct Model {
    current: Rc<RefCell<State>>,
    panel: Rc<RefCell<Option<gpui_kit::WeakEntity<panel::Panel>>>>,
    desired: Rc<Cell<Gates>>,
    actions: mpsc::Sender<Action>,
    confirm: Rc<Cell<Option<Action>>>,
    tray_menu: Option<tray_icon::menu::Menu>,
    opening: Rc<Cell<bool>>,
}

#[derive(Clone, Copy)]
struct Gates {
    paused: bool,
    accepting: bool,
}

impl Model {
    fn refresh(&self, cx: &mut App) {
        if let Some(view) = self.panel.borrow().as_ref().and_then(|weak| weak.upgrade()) {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    fn send(&self, action: Action) {
        let _ = self.actions.send(action);
    }

    fn show(&self, cx: &mut App) {
        cx.activate(true);
        if let Some(window) = cx.windows().first() {
            let _ = window.update(cx, |_, window, _| window.activate_window());
            return;
        }
        if self.opening.replace(true) {
            return;
        }
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Gridthumb".into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::centered(None, size(px(860.), px(600.)), cx)),
            window_min_size: Some(size(px(720.), px(460.))),
            icon: image::load_from_memory(ICON)
                .ok()
                .map(|i| Arc::new(i.into_rgba8())),
            ..Default::default()
        };
        let model = self.clone();
        let task = gpui_kit::open_window(options, cx, move |window, cx| {
            let on_close = model.clone();
            window.on_window_should_close(cx, move |_, _| {
                if on_close.tray_menu.is_some() {
                    on_close.confirm.set(None);
                    true
                } else {
                    on_close.send(Action::Quit);
                    false
                }
            });
            let panel = cx.new(|_| panel::Panel::new(model.clone()));
            *model.panel.borrow_mut() = Some(panel.downgrade());
            panel
        });
        let model = self.clone();
        cx.spawn(async move |_| {
            let result = task.await;
            model.opening.set(false);
            if let Err(error) = result {
                show_error(&format!("打开控制面板失败\n{error:#}"));
                if model.tray_menu.is_none() {
                    model.send(Action::Quit);
                }
            }
        })
        .detach();
    }

    fn dispatch(&self, mut action: Action, service: &Supervisor, cx: &mut App) {
        if action == Action::Show {
            self.show(cx);
            return;
        }
        if action == Action::Hide && self.tray_menu.is_some() {
            self.confirm.set(None);
            for window in cx.windows() {
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
            return;
        }
        if action == Action::Confirm {
            let Some(intent) = self.confirm.take() else {
                return;
            };
            action = intent;
        } else if matches!(action, Action::Restart | Action::Quit)
            && !self.current.borrow().snapshot.jobs.is_empty()
        {
            self.confirm.set(Some(action));
            self.show(cx);
            self.refresh(cx);
            return;
        }
        self.confirm.set(None);
        match action {
            Action::Pause | Action::Intake => {
                let mut gates = self.desired.get();
                if action == Action::Pause {
                    gates.paused = !gates.paused;
                } else {
                    gates.accepting = !gates.accepting;
                }
                self.desired.set(gates);
                service.send(Intent::Set {
                    paused: gates.paused,
                    accepting: gates.accepting,
                });
            }
            Action::Restart => service.send(Intent::Restart),
            Action::Quit => service.send(Intent::Quit),
            _ => {}
        }
        self.refresh(cx);
    }
}

fn launch(opts: Options, cx: &mut App) {
    gpui_kit::init(cx);
    Theme::change(ThemeMode::Light, None, cx);
    cx.set_text_rendering_mode(gpui_kit::TextRenderingMode::Grayscale);
    let mut tray = tray::Tray::new()
        .map_err(|err| eprintln!("Tray error: {err}"))
        .ok();
    let service = Supervisor::start(opts.cli, opts.ya, opts.jobs);
    let (actions, rx) = mpsc::channel();
    let model = Model {
        current: Rc::new(RefCell::new(service.latest())),
        panel: Rc::new(RefCell::new(None)),
        desired: Rc::new(Cell::new(Gates {
            paused: false,
            accepting: true,
        })),
        actions,
        confirm: Rc::new(Cell::new(None)),
        tray_menu: tray.as_ref().map(tray::Tray::menu),
        opening: Rc::new(Cell::new(false)),
    };
    if let Some(tray) = &mut tray {
        tray.sync(&model.current.borrow());
    }
    if !opts.tray_only || tray.is_none() {
        model.show(cx);
    }
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(75))
                .await;
            let state = service.latest();
            if matches!(state.link, Link::Exited) {
                drop(tray);
                cx.update(|cx| cx.quit());
                return;
            }
            cx.update(|cx| {
                if *model.current.borrow() != state {
                    if let Some(tray) = &mut tray {
                        tray.sync(&state);
                    }
                    *model.current.borrow_mut() = state;
                    model.refresh(cx);
                }
                if let Some(tray) = &tray {
                    while let Some(action) = tray.poll() {
                        model.dispatch(action, &service, cx);
                    }
                }
                for action in rx.try_iter() {
                    model.dispatch(action, &service, cx);
                }
            });
        }
    })
    .detach();
}

fn show_error(message: &str) {
    eprintln!("{message}");
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
        let text: Vec<_> = message.encode_utf16().chain([0]).collect();
        let title: Vec<_> = "Gridthumb".encode_utf16().chain([0]).collect();
        // Both UTF-16 buffers remain live through the modal call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_ICONERROR,
            );
        }
    }
}

fn main() {
    let opts = match Options::read() {
        Ok(opts) => opts,
        Err(err) => return show_error(&err.to_string()),
    };
    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| launch(opts, cx));
}
