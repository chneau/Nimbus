use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use parking_lot::Mutex;
use winit::event_loop::EventLoopProxy;
use xcloud::stream::StreamHandle;

use crate::gamepad::PadEvent;

#[derive(Debug, Clone)]
pub enum UiMsg {
    Input(UiInput),
    Resize { width: u32, height: u32, scale: f32 },
    Nav(NavAction),
    Scroll { dx: f32, dy: f32 },
    ToggleMenu,
    ToggleStats,
    AppResumed,
    Gamepads(Vec<(u8, String)>),
    Quit,
}

#[derive(Debug, Clone)]
pub enum UiInput {
    PointerMoved(egui::Pos2),
    PointerButton {
        pos: egui::Pos2,
        button: egui::PointerButton,
        pressed: bool,
    },
    PointerGone,
    Scroll {
        delta: egui::Vec2,
        unit: egui::MouseWheelUnit,
    },
    Key {
        key: egui::Key,
        pressed: bool,
        modifiers: egui::Modifiers,
    },
    Text(String),
    Focus(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavAction {
    Up,
    Down,
    Left,
    Right,
    Activate,
    Back,
    PrevTab,
    NextTab,
    Secondary,
}

#[derive(Debug, Clone)]
pub enum MainMsg {
    SetFullscreen(bool),
    ToggleFullscreen,
    TextInput(bool),
    ShowCursor(bool),
    PressNexus,
    Fatal(String),
    Quit,
}

pub enum AppEvent {
    Main(MainMsg),
    Pad(PadEvent),
}

#[derive(Clone)]
pub struct MainTx(pub EventLoopProxy<AppEvent>);

impl MainTx {
    pub fn send(&self, msg: MainMsg) -> Result<(), ()> {
        self.0.send_event(AppEvent::Main(msg)).map_err(|_| ())
    }
}

pub struct Shared {
    pub stream: Mutex<Option<StreamHandle>>,
    pub menu_open: AtomicBool,
    deadzone_bits: AtomicU32,
    dedup: AtomicBool,
    present_fps: AtomicU32,
}

impl Shared {
    pub fn new(deadzone: f32) -> Self {
        Self {
            stream: Mutex::new(None),
            menu_open: AtomicBool::new(false),
            deadzone_bits: AtomicU32::new(deadzone.to_bits()),
            dedup: AtomicBool::new(true),
            present_fps: AtomicU32::new(0),
        }
    }

    pub fn deadzone(&self) -> f32 {
        f32::from_bits(self.deadzone_bits.load(Ordering::Relaxed))
    }

    pub fn set_deadzone(&self, v: f32) {
        self.deadzone_bits.store(v.to_bits(), Ordering::Relaxed);
    }

    pub fn dedup(&self) -> bool {
        self.dedup.load(Ordering::Relaxed)
    }

    pub fn set_dedup(&self, v: bool) {
        self.dedup.store(v, Ordering::Relaxed);
    }

    pub fn present_fps(&self) -> u32 {
        self.present_fps.load(Ordering::Relaxed)
    }

    pub fn set_present_fps(&self, v: u32) {
        self.present_fps.store(v, Ordering::Relaxed);
    }

    pub fn menu_open(&self) -> bool {
        self.menu_open.load(Ordering::Relaxed)
    }

    pub fn game_input(&self) -> Option<StreamHandle> {
        if self.menu_open() {
            return None;
        }
        self.stream.lock().clone()
    }

    pub fn is_streaming(&self) -> bool {
        self.stream.lock().is_some()
    }
}
