pub mod report {
    pub const METADATA: u16 = 1;
    pub const GAMEPAD: u16 = 2;
    pub const POINTER: u16 = 4;
    pub const CLIENT_METADATA: u16 = 8;
    pub const SERVER_METADATA: u16 = 16;
    pub const MOUSE: u16 = 32;
    pub const KEYBOARD: u16 = 64;
    pub const VIBRATION: u16 = 128;
}

pub mod button {
    pub const NEXUS: u16 = 1 << 1;
    pub const MENU: u16 = 1 << 2;
    pub const VIEW: u16 = 1 << 3;
    pub const A: u16 = 1 << 4;
    pub const B: u16 = 1 << 5;
    pub const X: u16 = 1 << 6;
    pub const Y: u16 = 1 << 7;
    pub const DPAD_UP: u16 = 1 << 8;
    pub const DPAD_DOWN: u16 = 1 << 9;
    pub const DPAD_LEFT: u16 = 1 << 10;
    pub const DPAD_RIGHT: u16 = 1 << 11;
    pub const LEFT_SHOULDER: u16 = 1 << 12;
    pub const RIGHT_SHOULDER: u16 = 1 << 13;
    pub const LEFT_THUMB: u16 = 1 << 14;
    pub const RIGHT_THUMB: u16 = 1 << 15;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub buttons: u16,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub left_trigger: u16,
    pub right_trigger: u16,
}

impl GamepadState {
    pub fn pressed(&self, b: u16) -> bool {
        self.buttons & b != 0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameMetadata {
    pub server_data_key: u32,
    pub first_packet_arrival_ms: u32,
    pub submitted_ms: u32,
    pub decoded_ms: u32,
    pub rendered_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub vkey: u8,
    pub pressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vibration {
    pub gamepad_index: u8,
    pub left_motor: u8,
    pub right_motor: u8,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub duration_ms: u16,
    pub delay_ms: u16,
    pub repeat: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerInput {
    Vibration(Vibration),
    VideoSize { width: u32, height: u32 },
}

pub fn parse_server_packet(data: &[u8], version: u8) -> Option<ServerInput> {
    let (kind, o) = if version >= 8 {
        let bytes = data.get(0..2)?;
        (u16::from_le_bytes([bytes[0], bytes[1]]), 2)
    } else {
        (*data.first()? as u16, 1)
    };
    if kind & report::VIBRATION != 0 {
        let d = data.get(o..o + 11)?;
        return Some(ServerInput::Vibration(Vibration {
            gamepad_index: d[1],
            left_motor: d[2],
            right_motor: d[3],
            left_trigger: d[4],
            right_trigger: d[5],
            duration_ms: u16::from_le_bytes([d[6], d[7]]),
            delay_ms: u16::from_le_bytes([d[8], d[9]]),
            repeat: d[10],
        }));
    }
    if kind & report::SERVER_METADATA != 0 {
        let d = data.get(o..o + 8)?;
        let height = u32::from_le_bytes(d[0..4].try_into().ok()?);
        let width = u32::from_le_bytes(d[4..8].try_into().ok()?);
        return Some(ServerInput::VideoSize { width, height });
    }
    None
}

#[derive(Debug)]
pub struct InputEncoder {
    sequence: u32,
    version: u8,
}

impl Default for InputEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl InputEncoder {
    pub fn new() -> Self {
        Self::with_version(9)
    }

    pub fn with_version(version: u8) -> Self {
        Self {
            sequence: 0,
            version,
        }
    }

    pub fn version(&self) -> u8 {
        self.version
    }

    fn header(&self, buf: &mut Vec<u8>, report_type: u16, sequence: u32, timestamp_ms: f64) {
        if self.version >= 8 {
            buf.extend_from_slice(&report_type.to_le_bytes());
        } else {
            buf.push(report_type as u8);
        }
        buf.extend_from_slice(&sequence.to_le_bytes());
        buf.extend_from_slice(&timestamp_ms.to_le_bytes());
    }

    pub fn client_metadata(&mut self, max_touchpoints: u8, timestamp_ms: f64) -> Vec<u8> {
        let mut buf = Vec::with_capacity(15);
        self.header(&mut buf, report::CLIENT_METADATA, 0, timestamp_ms);
        buf.push(max_touchpoints);
        buf
    }

    pub fn encode(
        &mut self,
        timestamp_ms: f64,
        metadata: &[FrameMetadata],
        gamepads: &[(u8, GamepadState)],
        keys: &[KeyEvent],
    ) -> Option<Vec<u8>> {
        let mut report_type = 0u16;
        if !metadata.is_empty() {
            report_type |= report::METADATA;
        }
        if !gamepads.is_empty() {
            report_type |= report::GAMEPAD;
        }
        if !keys.is_empty() {
            report_type |= report::KEYBOARD;
        }
        if report_type == 0 {
            return None;
        }
        self.sequence = self.sequence.wrapping_add(1);

        let mut buf = Vec::with_capacity(
            14 + 1 + metadata.len() * 28 + 1 + gamepads.len() * 23 + 1 + keys.len() * 3,
        );
        self.header(&mut buf, report_type, self.sequence, timestamp_ms);

        if !metadata.is_empty() {
            let metadata = &metadata[..metadata.len().min(255)];
            buf.push(metadata.len() as u8);
            let now = timestamp_ms as u32;
            for m in metadata {
                for v in [
                    m.server_data_key,
                    m.first_packet_arrival_ms,
                    m.submitted_ms,
                    m.decoded_ms,
                    m.rendered_ms,
                    now,
                    now,
                ] {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
        }

        if !gamepads.is_empty() {
            buf.push(gamepads.len() as u8);
            for (index, g) in gamepads {
                buf.push(*index);
                buf.extend_from_slice(&g.buttons.to_le_bytes());
                buf.extend_from_slice(&g.left_x.to_le_bytes());
                buf.extend_from_slice(&g.left_y.to_le_bytes());
                buf.extend_from_slice(&g.right_x.to_le_bytes());
                buf.extend_from_slice(&g.right_y.to_le_bytes());
                buf.extend_from_slice(&g.left_trigger.to_le_bytes());
                buf.extend_from_slice(&g.right_trigger.to_le_bytes());
                buf.extend_from_slice(&1u32.to_le_bytes());
                buf.extend_from_slice(&1u32.to_be_bytes());
            }
        }

        if !keys.is_empty() {
            buf.push(keys.len() as u8);
            for k in keys {
                buf.push(2);
                buf.push(k.pressed as u8);
                buf.push(k.vkey);
            }
        }

        Some(buf)
    }
}

pub fn stick(x: f32, y: f32, deadzone: f32) -> (i16, i16) {
    let (fx, fy) = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0));
    let mag = (fx * fx + fy * fy).sqrt();
    if mag <= deadzone || mag == 0.0 {
        return (0, 0);
    }
    let scaled = ((mag - deadzone) / (1.0 - deadzone)).min(1.0);
    let k = scaled / mag;
    let to_i16 = |v: f32| (v * 32767.0).round().clamp(-32767.0, 32767.0) as i16;
    (to_i16(fx * k), to_i16(fy * k))
}

pub fn trigger(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}
