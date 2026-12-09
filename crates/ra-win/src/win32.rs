//! KERNEL32, USER32, GDI32, WINMM, OLE32 and the DLL entry points
//! (DirectDrawCreate, DirectSoundCreate, DirectInputCreateA, Bink).

use ra_x86::{Flow, Machine};

use crate::vfs::OpenFile;
use crate::{arg, cstr, put_str, ret, zero, Event, Msg, Platform, ThreadState, Thunk, Timer};


pub enum Handle {
    File(OpenFile),
    Event,
    Thread(u32),
    Find { entries: Vec<(String, u64, bool)>, next: usize },
    Std(u32),
    Module(String),
    Heap,
    Process,
}

const INVALID: u32 = 0xFFFF_FFFF;
const FAKE_MODULE: u32 = 0x7700_0000;

/// Windows XP, so the C library takes its NT paths.
const VERSION: u32 = 0x0A28_0105;

fn file_handle(p: &mut Platform, h: u32) -> Option<&mut OpenFile> {
    match p.handles.get_mut(&h) {
        Some(Handle::File(f)) => Some(f),
        _ => None,
    }
}

fn write_find_data(m: &mut Machine, a: u32, e: &(String, u64, bool)) {
    zero(m, a, 320);
    let _ = m.mem.write32(a, if e.2 { 0x10 } else { 0x20 });
    let _ = m.mem.write32(a + 32, e.1 as u32);
    put_str(m, a + 44, 260, &e.0);
}

fn post(p: &mut Platform, message: u32, wparam: u32, lparam: u32) {
    let hwnd = p.hwnd;
    p.messages.push_back(Msg { hwnd, message, wparam, lparam });
}

pub fn call(p: &mut Platform, m: &mut Machine, name: &str) -> Flow {
    let args: [u32; 12] = std::array::from_fn(|i| arg(m, i as u32));
    let a = |n: u32| args[n as usize];
    match name {
        // ---- process, module, version --------------------------------------
        "GetVersion" => ret(VERSION, 0),
        "GetCommandLineA" => {
            let s = m.alloc(64);
            put_str(m, s, 64, "Runaway.exe");
            ret(s, 0)
        }
        "GetStartupInfoA" => {
            zero(m, a(0), 68);
            let _ = m.mem.write32(a(0), 68);
            ret(0, 1)
        }
        "GetModuleHandleA" => {
            if a(0) == 0 {
                ret(0x0040_0000, 1)
            } else {
                let name = cstr(m, a(0));
                let h = p.new_handle(Handle::Module(name));
                ret(FAKE_MODULE + h, 1)
            }
        }
        "GetModuleFileNameA" => {
            let n = put_str(m, a(1), a(2), "C:\\Runaway\\Runaway.exe");
            ret(n, 3)
        }
        "GetCurrentProcess" => ret(0xFFFF_FFFF, 0),
        "GetCurrentThreadId" => ret(p.threads[p.current].id, 0),
        "ExitProcess" => Flow::Exit(a(0)),
        "TerminateProcess" => Flow::Exit(a(1)),
        "DebugBreak" => Flow::Stop("DebugBreak".into()),
        "OutputDebugStringA" => {
            let s = cstr(m, a(0));
            p.note(format!("OutputDebugString: {}", s.trim_end()));
            ret(0, 1)
        }
        "GetLastError" => ret(p.last_error, 0),
        "SetLastError" => {
            p.last_error = a(0);
            ret(0, 1)
        }
        "SetUnhandledExceptionFilter" => ret(0, 1),
        "UnhandledExceptionFilter" => ret(0, 1),
        "IsBadReadPtr" | "IsBadWritePtr" => {
            let bad = m.mem.slice(a(0), a(1).max(1)).is_err();
            ret(bad as u32, 2)
        }
        "SetEnvironmentVariableA" => ret(1, 2),
        "GetEnvironmentStrings" | "GetEnvironmentStringsW" => {
            let s = m.alloc(16);
            ret(s, 0)
        }
        "FreeEnvironmentStringsA" | "FreeEnvironmentStringsW" => ret(1, 1),

        // ---- code pages and strings ----------------------------------------
        "GetACP" => ret(1252, 0),
        "GetOEMCP" => ret(437, 0),
        "GetCPInfo" => {
            zero(m, a(1), 20);
            let _ = m.mem.write32(a(1), 1);
            let _ = m.mem.write8(a(1) + 4, b'?');
            ret(1, 2)
        }
        "MultiByteToWideChar" => {
            // (cp, flags, src, srclen, dst, dstlen)
            let (src, len, dst, cap) = (a(2), a(3) as i32, a(4), a(5));
            let bytes = if len < 0 {
                let mut v = m.mem.cstr(src, 1 << 20).unwrap_or_default();
                v.push(0);
                v
            } else {
                m.mem.slice(src, len as u32).map(|s| s.to_vec()).unwrap_or_default()
            };
            if cap == 0 {
                return ret(bytes.len() as u32, 6);
            }
            let n = bytes.len().min(cap as usize);
            for (i, &b) in bytes[..n].iter().enumerate() {
                let _ = m.mem.write16(dst + 2 * i as u32, b as u16);
            }
            ret(n as u32, 6)
        }
        "WideCharToMultiByte" => {
            // (cp, flags, src, srclen, dst, dstlen, default, used)
            let (src, len, dst, cap) = (a(2), a(3) as i32, a(4), a(5));
            let mut chars = Vec::new();
            let mut i = 0;
            loop {
                if len >= 0 && i >= len as u32 {
                    break;
                }
                let c = m.mem.read16(src + 2 * i).unwrap_or(0);
                chars.push(if c < 256 { c as u8 } else { b'?' });
                i += 1;
                if len < 0 && c == 0 {
                    break;
                }
            }
            if cap == 0 {
                return ret(chars.len() as u32, 8);
            }
            let n = chars.len().min(cap as usize);
            if let Ok(d) = m.mem.slice_mut(dst, n as u32) {
                d.copy_from_slice(&chars[..n]);
            }
            ret(n as u32, 8)
        }
        "GetStringTypeW" | "LCMapStringW" | "CompareStringW" => {
            // Not implemented: the C library then falls back to the A versions.
            p.last_error = 120;
            let n = match name {
                "GetStringTypeW" => 4,
                _ => 6,
            };
            ret(0, n)
        }
        "GetStringTypeA" => {
            // (locale, type, src, len, out)
            let (src, len, out) = (a(2), a(3) as i32, a(4));
            let bytes = if len < 0 { m.mem.cstr(src, 4096).unwrap_or_default() } else {
                m.mem.slice(src, len as u32).map(|s| s.to_vec()).unwrap_or_default()
            };
            for (i, &c) in bytes.iter().enumerate() {
                let mut t = 0u16;
                if c.is_ascii_uppercase() { t |= 0x1 | 0x100; }
                if c.is_ascii_lowercase() { t |= 0x2 | 0x100; }
                if c.is_ascii_digit() { t |= 0x4; }
                if c == b' ' || (9..=13).contains(&c) { t |= 0x8; }
                if c.is_ascii_punctuation() { t |= 0x10; }
                if c < 32 || c == 127 { t |= 0x20; }
                if c == b' ' || c == b'\t' { t |= 0x40; }
                if c.is_ascii_hexdigit() { t |= 0x80; }
                let _ = m.mem.write16(out + 2 * i as u32, t);
            }
            ret(1, 5)
        }
        "LCMapStringA" => {
            // (locale, flags, src, len, dst, cap): upper/lower case mapping.
            let (flags, src, len, dst, cap) = (a(1), a(2), a(3) as i32, a(4), a(5));
            let mut bytes = if len < 0 { let mut v = m.mem.cstr(src, 4096).unwrap_or_default(); v.push(0); v } else {
                m.mem.slice(src, len as u32).map(|s| s.to_vec()).unwrap_or_default()
            };
            for c in bytes.iter_mut() {
                if flags & 0x100 != 0 { *c = c.to_ascii_lowercase(); }
                if flags & 0x200 != 0 { *c = c.to_ascii_uppercase(); }
            }
            if cap == 0 {
                return ret(bytes.len() as u32, 6);
            }
            let n = bytes.len().min(cap as usize);
            if let Ok(d) = m.mem.slice_mut(dst, n as u32) {
                d.copy_from_slice(&bytes[..n]);
            }
            ret(n as u32, 6)
        }
        "CompareStringA" => {
            let (flags, s1, l1, s2, l2) = (a(1), a(2), a(3) as i32, a(4), a(5) as i32);
            let get = |s, l: i32| if l < 0 { m.mem.cstr(s, 4096).unwrap_or_default() } else { m.mem.slice(s, l as u32).map(|v| v.to_vec()).unwrap_or_default() };
            let (mut x, mut y) = (get(s1, l1), get(s2, l2));
            if flags & 1 != 0 {
                x.make_ascii_lowercase();
                y.make_ascii_lowercase();
            }
            ret(match x.cmp(&y) { std::cmp::Ordering::Less => 1, std::cmp::Ordering::Equal => 2, _ => 3 }, 6)
        }

        // ---- memory ---------------------------------------------------------
        "HeapCreate" => ret(p.new_handle(Handle::Heap), 3),
        "HeapDestroy" => ret(1, 1),
        "HeapValidate" => ret(1, 3),
        "HeapAlloc" => {
            let size = a(2);
            let ptr = m.alloc(size);
            p.heap_sizes.insert(ptr, size);
            ret(ptr, 3)
        }
        "HeapReAlloc" => {
            let (old, size) = (a(2), a(3));
            let ptr = m.alloc(size);
            let n = p.heap_sizes.get(&old).copied().unwrap_or(0).min(size);
            if let Ok(b) = m.mem.slice(old, n).map(|b| b.to_vec())
                && let Ok(d) = m.mem.slice_mut(ptr, n) {
                    d.copy_from_slice(&b);
                }
            p.heap_sizes.insert(ptr, size);
            ret(ptr, 4)
        }
        "HeapFree" => ret(1, 3),
        "HeapSize" => ret(p.heap_sizes.get(&a(2)).copied().unwrap_or(0), 3),
        "VirtualAlloc" => {
            let (addr, size) = (a(0), a(1));
            if addr != 0 && p.heap_sizes.contains_key(&addr) {
                return ret(addr, 4); // commit inside an earlier reservation
            }
            if addr != 0 {
                // A commit inside a reservation: it's already backed.
                if m.mem.slice(addr, size.max(1)).is_ok() {
                    return ret(addr, 4);
                }
            }
            let ptr = m.alloc(size);
            p.heap_sizes.insert(ptr, size);
            ret(ptr, 4)
        }
        "VirtualFree" => ret(1, 3),
        "InterlockedIncrement" | "InterlockedDecrement" => {
            let v = m.mem.read32(a(0)).unwrap_or(0);
            let v = if name == "InterlockedIncrement" { v.wrapping_add(1) } else { v.wrapping_sub(1) };
            let _ = m.mem.write32(a(0), v);
            ret(v, 1)
        }
        "TlsAlloc" => {
            let n = p.tls.iter().map(|t| t.len()).max().unwrap_or(0) as u32 + 1;
            ret(n, 0)
        }
        "TlsSetValue" => {
            let cur = p.current;
            p.tls[cur].insert(a(0), a(1));
            ret(1, 2)
        }
        "TlsGetValue" => {
            let cur = p.current;
            ret(p.tls[cur].get(&a(0)).copied().unwrap_or(0), 1)
        }
        "InitializeCriticalSection" | "EnterCriticalSection" | "LeaveCriticalSection"
        | "DeleteCriticalSection" => ret(0, 1),

        // ---- time -----------------------------------------------------------
        "GetLocalTime" | "GetSystemTime" => {
            let ms = p.now(m);
            let fields = [2003u16, 6, 0, 1, 12, ((ms / 60000) % 60) as u16, ((ms / 1000) % 60) as u16, (ms % 1000) as u16];
            for (i, v) in fields.iter().enumerate() {
                let _ = m.mem.write16(a(0) + 2 * i as u32, *v);
            }
            ret(0, 1)
        }
        "GetTimeZoneInformation" => {
            zero(m, a(0), 172);
            ret(0, 1)
        }
        "GetTickCount" | "timeGetTime" => ret(p.now(m) as u32, 0),
        "Sleep" => {
            if p.current != 0 {
                // A worker sleeps until the virtual clock passes its wake time.
                let now = p.now(m);
                let cur = p.current;
                match p.threads[cur].wake_at {
                    Some(t) if now >= t => {
                        p.threads[cur].wake_at = None;
                        return ret(0, 1);
                    }
                    Some(_) => return Flow::Yield,
                    None => {
                        p.threads[cur].wake_at = Some(now + a(0) as u64);
                        return Flow::Yield;
                    }
                }
            }
            p.idle((a(0) as u64).clamp(1, 20));
            if let Err(e) = p.service(m) {
                return Flow::Stop(format!("{e}"));
            }
            ret(0, 1)
        }
        "timeGetDevCaps" => {
            let _ = m.mem.write32(a(0), 1);
            let _ = m.mem.write32(a(0) + 4, 1_000_000);
            ret(0, 2)
        }
        "timeBeginPeriod" | "timeEndPeriod" => ret(0, 1),
        "timeSetEvent" => {
            // (delay, resolution, callback, user, flags)
            let id = p.timers.len() as u32 + 1;
            let now = p.now(m);
            p.timers.push(Timer {
                id,
                callback: a(2),
                user: a(3),
                period: a(0).max(1) as u64,
                next_due: now + a(0).max(1) as u64,
                periodic: a(4) & 1 != 0,
            });
            p.note(format!("timeSetEvent({} ms, callback {:#x})", a(0), a(2)));
            ret(id, 5)
        }
        "timeKillEvent" => {
            p.timers.retain(|t| t.id != a(0));
            ret(0, 1)
        }

        // ---- files ----------------------------------------------------------
        "CreateFileA" => {
            // (name, access, share, security, disposition, flags, template)
            let fname = cstr(m, a(0));
            let disposition = a(4);
            let create = matches!(disposition, 1 | 2); // CREATE_NEW, CREATE_ALWAYS
            let must_exist = matches!(disposition, 3 | 5); // OPEN_EXISTING, TRUNCATE_EXISTING
            let write = a(1) & 0x4000_0000 != 0; // GENERIC_WRITE
            match p.vfs.open_mode(&fname, create, must_exist, write) {
                Some(f) => {
                    if write {
                        let where_ = match &f.backing {
                            crate::vfs::Backing::Disk { writable: true, .. } => "on disk",
                            _ => "in memory",
                        };
                        p.note(format!("opened for writing ({where_}): {fname}"));
                    }
                    let h = p.new_handle(Handle::File(f));
                    ret(h, 7)
                }
                None => {
                    p.last_error = 2;
                    ret(INVALID, 7)
                }
            }
        }
        "ReadFile" => {
            // (h, buf, n, &read, overlapped)
            let (h, buf, n, out) = (a(0), a(1), a(2), a(3));
            let mut data = vec![0u8; n as usize];
            let Some(Handle::File(mut f)) = p.handles.remove(&h) else {
                return Flow::Stop(format!("ReadFile on bad handle {h:#x}"));
            };
            let got = p.vfs.read(&mut f, &mut data);
            p.handles.insert(h, Handle::File(f));
            if let Ok(d) = m.mem.slice_mut(buf, got as u32) {
                d.copy_from_slice(&data[..got]);
            }
            if out != 0 {
                let _ = m.mem.write32(out, got as u32);
            }
            ret(1, 5)
        }
        "WriteFile" => {
            let (h, buf, n, out) = (a(0), a(1), a(2), a(3));
            let data = m.mem.slice(buf, n).map(|d| d.to_vec()).unwrap_or_default();
            let written = match p.handles.remove(&h) {
                Some(Handle::File(mut f)) => {
                    let w = p.vfs.write(&mut f, &data);
                    p.handles.insert(h, Handle::File(f));
                    w
                }
                Some(other) => {
                    if matches!(other, Handle::Std(_)) {
                        p.note(format!("stdout: {}", String::from_utf8_lossy(&data).trim_end()));
                    }
                    p.handles.insert(h, other);
                    data.len()
                }
                None => data.len(),
            };
            if out != 0 {
                let _ = m.mem.write32(out, written as u32);
            }
            ret(1, 5)
        }
        "SetFilePointer" => {
            // (h, low, &high, method)
            let (h, low, high_ptr, method) = (a(0), a(1) as i32 as i64, a(2), a(3));
            let size = match p.handles.get(&h) {
                Some(Handle::File(f)) => p.vfs.size(f),
                _ => return ret(INVALID, 4),
            };
            let f = file_handle(p, h).unwrap();
            let base = match method {
                0 => 0,
                1 => f.pos as i64,
                _ => size as i64,
            };
            f.pos = (base + low).max(0) as u64;
            if high_ptr != 0 {
                let _ = m.mem.write32(high_ptr, 0);
            }
            ret(f.pos as u32, 4)
        }
        "SetEndOfFile" | "FlushFileBuffers" => ret(1, 1),
        "GetFileType" => {
            let t = match p.handles.get(&a(0)) {
                Some(Handle::File(_)) => 1,
                Some(Handle::Std(_)) => 2,
                _ => 0,
            };
            ret(t, 1)
        }
        "GetStdHandle" => {
            let n = a(0);
            ret(p.new_handle(Handle::Std(n)), 1)
        }
        "SetStdHandle" => ret(1, 2),
        "SetHandleCount" => ret(a(0), 1),
        "CloseHandle" => {
            p.handles.remove(&a(0));
            ret(1, 1)
        }
        "DeleteFileA" => {
            let f = cstr(m, a(0));
            let ok = p.vfs.delete(&f);
            ret(ok as u32, 1)
        }
        "GetFileAttributesA" => {
            let f = cstr(m, a(0));
            match p.vfs.exists(&f) {
                Some(true) => ret(0x10, 1),
                Some(false) => ret(0x20, 1),
                None => {
                    p.last_error = 2;
                    ret(INVALID, 1)
                }
            }
        }
        "SetFileAttributesA" => ret(1, 2),
        "CreateDirectoryA" => ret(1, 2),
        "GetCurrentDirectoryA" => ret(put_str(m, a(1), a(0), "C:\\Runaway"), 2),
        "SetCurrentDirectoryA" => ret(1, 1),
        "GetDiskFreeSpaceA" => {
            // (root, sectors/cluster, bytes/sector, free clusters, total clusters)
            for (i, v) in [8u32, 512, 0x10_0000, 0x20_0000].iter().enumerate() {
                if a(1 + i as u32) != 0 {
                    let _ = m.mem.write32(a(1 + i as u32), *v);
                }
            }
            ret(1, 5)
        }
        "FindFirstFileA" => {
            let pat = cstr(m, a(0));
            let entries = p.vfs.list(&pat);
            if entries.is_empty() {
                p.last_error = 2;
                return ret(INVALID, 2);
            }
            write_find_data(m, a(1), &entries[0]);
            let h = p.new_handle(Handle::Find { entries, next: 1 });
            ret(h, 2)
        }
        "FindNextFileA" => {
            let (h, out) = (a(0), a(1));
            let e = match p.handles.get_mut(&h) {
                Some(Handle::Find { entries, next }) if *next < entries.len() => {
                    *next += 1;
                    entries[*next - 1].clone()
                }
                _ => {
                    p.last_error = 18;
                    return ret(0, 2);
                }
            };
            write_find_data(m, out, &e);
            ret(1, 2)
        }
        "FindClose" => {
            p.handles.remove(&a(0));
            ret(1, 1)
        }
        "GetPrivateProfileStringA" => {
            // (section, key, default, out, size, file)
            let (sec, key, def) = (cstr(m, a(0)), cstr(m, a(1)), cstr(m, a(2)));
            let v = p
                .cfg
                .ini
                .get(&(sec.to_ascii_lowercase(), key.to_ascii_lowercase()))
                .cloned()
                .unwrap_or(def);
            p.note(format!("ini [{sec}] {key} = {v:?}"));
            let n = put_str(m, a(3), a(4), &v);
            ret(n, 6)
        }

        // ---- threads, events, processes -------------------------------------
        "CreateThread" => {
            // (security, stack, start, param, flags, &id)
            let id = p.spawn(m, a(2), a(3));
            if a(5) != 0 {
                let _ = m.mem.write32(a(5), id);
            }
            p.note(format!("CreateThread(start {:#x}) -> thread {id:#x}", a(2)));
            ret(p.new_handle(Handle::Thread(id)), 6)
        }
        "CreateEventA" => {
            let h = p.new_handle(Handle::Event);
            p.events.insert(h, Event { signaled: a(2) != 0, manual_reset: a(1) != 0 });
            ret(h, 4)
        }
        "WaitForSingleObject" | "WaitForMultipleObjects" => {
            let (handles, timeout, n) = if name == "WaitForSingleObject" {
                (vec![a(0)], a(1), 2)
            } else {
                let count = a(0);
                let hs = (0..count).map(|i| m.mem.read32(a(1) + 4 * i).unwrap_or(0)).collect();
                (hs, a(3), 4)
            };
            for (i, &h) in handles.iter().enumerate() {
                if p.take_event(h) {
                    return ret(i as u32, n);
                }
                if let Some(Handle::Thread(id)) = p.handles.get(&h) {
                    let done = p.threads.iter().any(|t| t.id == *id && t.state == ThreadState::Finished);
                    if done {
                        return ret(i as u32, n);
                    }
                }
            }
            if timeout == 0 {
                return ret(0x102, n); // WAIT_TIMEOUT
            }
            Flow::Yield
        }
        "CreateProcessA" => {
            let cmd = cstr(m, a(1));
            p.note(format!("CreateProcess refused: {cmd}"));
            p.last_error = 2;
            ret(0, 10)
        }
        "GetExitCodeProcess" => ret(0, 2),

        // ---- DLLs -------------------------------------------------------------
        "LoadLibraryA" => {
            let lib = cstr(m, a(0)).to_ascii_uppercase();
            // D3D8 is only loaded by the DirectX version check.
            let known = ["DDRAW.DLL", "DINPUT.DLL", "DSOUND.DLL", "D3D8.DLL", "USER32.DLL", "KERNEL32.DLL"];
            if known.iter().any(|k| lib.ends_with(k)) {
                let h = p.new_handle(Handle::Module(lib));
                ret(FAKE_MODULE + h, 1)
            } else {
                p.note(format!("LoadLibrary refused: {lib}"));
                ret(0, 1)
            }
        }
        "FreeLibrary" => ret(1, 1),
        "GetProcAddress" => {
            let fname = cstr(m, a(1));
            let known = [
                "DirectDrawCreate", "DirectDrawCreateEx", "DirectInputCreateA", "DirectSoundCreate",
                "MessageBoxA", "GetActiveWindow", "GetLastActivePopup",
            ];
            if known.contains(&fname.as_str()) {
                let t = p.new_thunk(m, Thunk::Api(fname));
                ret(t, 2)
            } else {
                p.note(format!("GetProcAddress refused: {fname}"));
                ret(0, 2)
            }
        }

        // ---- USER32 -------------------------------------------------------------
        "RegisterClassExA" => {
            p.wndproc = m.mem.read32(a(0) + 8).unwrap_or(0);
            ret(0xC001, 1)
        }
        "CreateWindowExA" => {
            p.hwnd = 0x0001_0010;
            p.window_title = cstr(m, a(2));
            ret(p.hwnd, 12)
        }
        "ShowWindow" => {
            post(p, 0x1C, 1, 0); // WM_ACTIVATEAPP (active)
            post(p, 0x06, 1, 0); // WM_ACTIVATE (WA_ACTIVE)
            ret(0, 2)
        }
        "UpdateWindow" => ret(1, 1),
        "LoadIconA" => ret(0x0002_0000, 2),
        "ShowCursor" => {
            p.cursor_count += if a(0) != 0 { 1 } else { -1 };
            ret(p.cursor_count as u32, 1)
        }
        "SetCursorPos" => ret(1, 2),
        "MessageBeep" => ret(1, 1),
        "MessageBoxA" => {
            let (text, title) = (cstr(m, a(1)), cstr(m, a(2)));
            p.note(format!("MessageBox [{title}] {text}"));
            ret(1, 4)
        }
        "GetActiveWindow" | "GetLastActivePopup" => ret(p.hwnd, if name == "GetActiveWindow" { 0 } else { 1 }),
        "PeekMessageA" => {
            // (msg, hwnd, min, max, remove)
            match p.messages.front().copied() {
                Some(msg) => {
                    write_msg(p, m, a(0), msg);
                    if a(4) & 1 != 0 {
                        p.messages.pop_front();
                    }
                    ret(1, 5)
                }
                None => {
                    if let Err(e) = p.idle_poll(m) {
                        return Flow::Stop(format!("{e}"));
                    }
                    ret(0, 5)
                }
            }
        }
        "GetMessageA" => match p.messages.pop_front() {
            Some(msg) => {
                write_msg(p, m, a(0), msg);
                ret((msg.message != 0x12) as u32, 4)
            }
            None => Flow::Yield,
        },
        "TranslateMessage" => {
            // WM_KEYDOWN of a character key -> WM_CHAR, queued next.
            let msg = a(0);
            let message = m.mem.read32(msg + 4).unwrap_or(0);
            let vk = m.mem.read32(msg + 8).unwrap_or(0);
            let ch = match vk {
                0x08 | 0x09 | 0x0D | 0x1B | 0x20 => Some(vk),
                0x30..=0x39 => Some(vk),
                0x41..=0x5A => Some(vk + 0x20),
                _ => None,
            };
            match (message, ch) {
                (0x100, Some(c)) if p.synth_chars => {
                    let hwnd = p.hwnd;
                    let lparam = m.mem.read32(msg + 12).unwrap_or(0);
                    p.messages.push_front(Msg { hwnd, message: 0x102, wparam: c, lparam });
                    ret(1, 1)
                }
                _ => ret(0, 1),
            }
        }
        "DispatchMessageA" => {
            let msg = a(0);
            let get = |o| m.mem.read32(msg + o).unwrap_or(0);
            let args = [get(0), get(4), get(8), get(12)];
            let proc_ = p.wndproc;
            match p.callback(m, proc_, &args) {
                Ok(r) => ret(r, 1),
                Err(e) => Flow::Stop(format!("window procedure: {e}")),
            }
        }
        "DefWindowProcA" => ret(0, 4),
        "PostQuitMessage" => {
            post(p, 0x12, a(0), 0);
            ret(0, 1)
        }

        // ---- GDI32 / OLE32 --------------------------------------------------------
        "GetStockObject" => ret(0x0003_0000 + a(0), 1),
        "GetPixel" => {
            let (hdc, x, y) = (a(0), a(1), a(2));
            ret(crate::ddraw::pixel(p, m, hdc, x, y, None), 3)
        }
        "SetPixel" => {
            let (hdc, x, y, c) = (a(0), a(1), a(2), a(3));
            ret(crate::ddraw::pixel(p, m, hdc, x, y, Some(c)), 4)
        }
        "CoInitialize" => ret(0, 1),
        "CoUninitialize" => ret(0, 0),
        "CoCreateInstance" => {
            // (clsid, outer, context, iid, out). Only DirectMusic, which the
            // DirectX version check creates and releases.
            let o = crate::com::new_object(p, m, crate::Iface::Unknown, 0);
            let _ = m.mem.write32(a(4), o);
            ret(0, 5)
        }

        // ---- DirectX entry points ----------------------------------------------------
        "DirectDrawCreate" | "DirectDrawCreateEx" => {
            let obj = crate::com::new_object(p, m, crate::Iface::DirectDraw, 0);
            let _ = m.mem.write32(a(1), obj);
            ret(0, if name == "DirectDrawCreate" { 3 } else { 4 })
        }
        "DirectSoundCreate" | "#1" => {
            let obj = crate::com::new_object(p, m, crate::Iface::DirectSound, 0);
            let _ = m.mem.write32(a(1), obj);
            ret(0, 3)
        }
        "DirectInputCreateA" => {
            let obj = crate::com::new_object(p, m, crate::Iface::DirectInput, 0);
            let _ = m.mem.write32(a(2), obj);
            ret(0, 4)
        }

        n if n.starts_with("_Bink") => crate::bink::call(p, m, n),

        _ => Flow::Stop(format!("unimplemented: {name}")),
    }
}

fn write_msg(p: &Platform, m: &mut Machine, a: u32, msg: Msg) {
    let t = p.now(m) as u32;
    for (i, v) in [msg.hwnd, msg.message, msg.wparam, msg.lparam, t, 0, 0].iter().enumerate() {
        let _ = m.mem.write32(a + 4 * i as u32, *v);
    }
}
