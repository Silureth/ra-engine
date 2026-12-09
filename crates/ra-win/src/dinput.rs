//! DirectInput: keyboard and mouse devices whose state the player (or a
//! headless script) sets.

use ra_x86::{Flow, Machine};

use crate::com::{new_object, Iface};
use crate::{arg, guid, ret, zero, Platform};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Keyboard,
    Mouse,
    Other,
}

pub struct DInput {
    pub devices: Vec<Kind>,
    /// DirectInput scan codes, 0x80 = down.
    pub keys: [u8; 256],
    /// Mouse movement since the last read, and buttons (0x80 = down).
    pub dx: i32,
    pub dy: i32,
    pub buttons: [u8; 4],
}

impl Default for DInput {
    fn default() -> Self {
        DInput { devices: Vec::new(), keys: [0; 256], dx: 0, dy: 0, buttons: [0; 4] }
    }
}

pub fn call(p: &mut Platform, m: &mut Machine, iface: Iface, method: u32, id: u32) -> Flow {
    let args: [u32; 12] = std::array::from_fn(|i| arg(m, i as u32));
    let a = |n: u32| args[n as usize];
    match (iface, method) {
        (Iface::DirectInput, 3) => {
            // CreateDevice(guid, out, outer)
            let g = guid(m, a(1));
            let kind = match u32::from_le_bytes([g[0], g[1], g[2], g[3]]) {
                0x6F1D_2B60 => Kind::Mouse,
                0x6F1D_2B61 => Kind::Keyboard,
                _ => Kind::Other,
            };
            p.dinput.devices.push(kind);
            p.note(format!("DirectInput device: {kind:?}"));
            let o = new_object(p, m, Iface::InputDevice, p.dinput.devices.len() as u32 - 1);
            let _ = m.mem.write32(a(2), o);
            ret(0, 4)
        }
        (Iface::DirectInput, 4) => ret(0, 5), // EnumDevices: none
        (Iface::DirectInput, 5) => ret(0, 2),
        (Iface::DirectInput, 7) => ret(0, 3),

        (Iface::InputDevice, 3) => ret(0, 2),
        (Iface::InputDevice, 5) => ret(0x8007_0002, 3), // GetProperty: not found
        (Iface::InputDevice, 6) => ret(0, 3),           // SetProperty
        (Iface::InputDevice, 7) | (Iface::InputDevice, 8) => ret(0, 1), // Acquire / Unacquire
        (Iface::InputDevice, 9) => {
            // GetDeviceState(size, data)
            let (size, data) = (a(1), a(2));
            zero(m, data, size);
            match p.dinput.devices.get(id as usize) {
                Some(Kind::Keyboard) => {
                    let keys = p.dinput.keys;
                    if let Ok(d) = m.mem.slice_mut(data, size.min(256)) {
                        d.copy_from_slice(&keys[..d.len()]);
                    }
                }
                Some(Kind::Mouse) => {
                    let _ = m.mem.write32(data, p.dinput.dx as u32);
                    let _ = m.mem.write32(data + 4, p.dinput.dy as u32);
                    for i in 0..4 {
                        let _ = m.mem.write8(data + 12 + i, p.dinput.buttons[i as usize]);
                    }
                    p.dinput.dx = 0;
                    p.dinput.dy = 0;
                }
                _ => {}
            }
            ret(0, 3)
        }
        (Iface::InputDevice, 10) => {
            // GetDeviceData(size, data, &count, flags): no buffered events.
            let _ = m.mem.write32(a(3), 0);
            ret(0, 5)
        }
        (Iface::InputDevice, 11) | (Iface::InputDevice, 12) => ret(0, 2),
        (Iface::InputDevice, 13) => ret(0, 3),
        _ => Flow::Stop(format!("unimplemented: {iface:?} method {method}")),
    }
}
