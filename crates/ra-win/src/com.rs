//! COM objects for the game: a guest object is `{vtable, id}`; each vtable
//! entry is a hooked address standing for (interface, method index).

use std::collections::HashMap;

use ra_x86::{Flow, Machine};

use crate::{arg, guid, ret, Platform, Thunk};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iface {
    DirectDraw,
    Surface,
    Clipper,
    Palette,
    Gamma,
    DirectSound,
    SoundBuffer,
    SoundNotify,
    Sound3DListener,
    Sound3DBuffer,
    DirectInput,
    InputDevice,
    /// An object only checked for existence and released (DirectMusic).
    Unknown,
}

impl Iface {
    /// Number of methods, IUnknown's three included.
    fn methods(self) -> u32 {
        match self {
            Iface::DirectDraw => 30,
            Iface::Surface => 49,
            Iface::Clipper => 9,
            Iface::Palette => 7,
            Iface::Gamma => 5,
            Iface::DirectSound => 11,
            Iface::SoundBuffer => 21,
            Iface::SoundNotify => 4,
            Iface::Sound3DListener => 18,
            Iface::Sound3DBuffer => 21,
            Iface::DirectInput => 10,
            Iface::InputDevice => 27,
            Iface::Unknown => 3,
        }
    }
}

#[derive(Default)]
pub struct Objects {
    vtables: HashMap<Iface, u32>,
    /// Guest object address -> (interface, id within its subsystem).
    pub by_addr: HashMap<u32, (Iface, u32)>,
}

impl Objects {
    pub fn id(&self, obj: u32) -> Option<u32> {
        self.by_addr.get(&obj).map(|&(_, id)| id)
    }
}

fn vtable(p: &mut Platform, m: &mut Machine, iface: Iface) -> u32 {
    if let Some(&vt) = p.com.vtables.get(&iface) {
        return vt;
    }
    let n = iface.methods();
    let vt = m.alloc(4 * n);
    for i in 0..n {
        let t = p.new_thunk(m, Thunk::Com { iface, method: i });
        let _ = m.mem.write32(vt + 4 * i, t);
    }
    p.com.vtables.insert(iface, vt);
    vt
}

/// Creates a guest object of `iface` for the subsystem's object `id`.
pub fn new_object(p: &mut Platform, m: &mut Machine, iface: Iface, id: u32) -> u32 {
    let vt = vtable(p, m, iface);
    let obj = m.alloc(16);
    let _ = m.mem.write32(obj, vt);
    let _ = m.mem.write32(obj + 4, id);
    p.com.by_addr.insert(obj, (iface, id));
    obj
}

const E_NOINTERFACE: u32 = 0x8000_4002;

fn query_interface(p: &mut Platform, m: &mut Machine, iface: Iface, this: u32) -> Flow {
    let iid = guid(m, arg(m, 1));
    let first = u32::from_le_bytes([iid[0], iid[1], iid[2], iid[3]]);
    let out = arg(m, 2);
    let id = p.com.id(this).unwrap_or(0);
    let obj = match (iface, first) {
        // IDirectDrawGammaControl
        (Iface::Surface, 0x69C1_1C3E) => Some(new_object(p, m, Iface::Gamma, id)),
        // IDirectSoundNotify, IDirectSound3DListener, IDirectSound3DBuffer
        (Iface::SoundBuffer, 0xB021_0783) => Some(new_object(p, m, Iface::SoundNotify, id)),
        (Iface::SoundBuffer, 0x279A_FA84) => Some(new_object(p, m, Iface::Sound3DListener, id)),
        (Iface::SoundBuffer, 0x279A_FA86) => Some(new_object(p, m, Iface::Sound3DBuffer, id)),
        // Other versions of the same interface (IDirectDraw2/4/7,
        // IDirectDrawSurface2..7, IDirectInputDevice2...): same object.
        (Iface::DirectDraw | Iface::Surface | Iface::DirectInput | Iface::InputDevice, _) => Some(this),
        _ => None,
    };
    match obj {
        Some(o) => {
            let _ = m.mem.write32(out, o);
            ret(0, 3)
        }
        None => {
            p.note(format!("{iface:?}::QueryInterface({first:#010x}) refused"));
            let _ = m.mem.write32(out, 0);
            ret(E_NOINTERFACE, 3)
        }
    }
}

pub fn call(p: &mut Platform, m: &mut Machine, iface: Iface, method: u32) -> Flow {
    let this = arg(m, 0);
    match method {
        0 => return query_interface(p, m, iface, this),
        1 => return ret(1, 1), // AddRef
        2 => return ret(0, 1), // Release (objects live for the whole run)
        _ => {}
    }
    let id = p.com.id(this).unwrap_or(0);
    match iface {
        Iface::DirectDraw | Iface::Surface | Iface::Clipper | Iface::Palette | Iface::Gamma => {
            crate::ddraw::call(p, m, iface, method, id)
        }
        Iface::DirectSound
        | Iface::SoundBuffer
        | Iface::SoundNotify
        | Iface::Sound3DListener
        | Iface::Sound3DBuffer => {
            crate::dsound::call(p, m, iface, method, id)
        }
        Iface::DirectInput | Iface::InputDevice => crate::dinput::call(p, m, iface, method, id),
        Iface::Unknown => Flow::Stop(format!("unimplemented: {iface:?} method {method}")),
    }
}
