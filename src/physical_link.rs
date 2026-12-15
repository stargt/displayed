//! Live DisplayPort transport properties. Reading the I/O Registry does not open
//! a WindowServer connection. Unsupported hardware simply yields no proof.
use std::ffi::{CStr, c_char, c_void};
use std::ptr;

type CFRef = *const c_void;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFRef;
    fn IOServiceAddMatchingNotification(
        port: super::IoNotificationPortRef,
        kind: *const c_char,
        matching: CFRef,
        callback: unsafe extern "C" fn(*mut c_void, u32),
        context: *mut c_void,
        iter: *mut u32,
    ) -> i32;
    fn IOServiceGetMatchingServices(port: u32, matching: CFRef, iter: *mut u32) -> i32;
    fn IOIteratorNext(iter: u32) -> u32;
    fn IOIteratorIsValid(iter: u32) -> u32;
    fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> i32;
    fn IORegistryEntryGetParentEntry(entry: u32, plane: *const c_char, parent: *mut u32) -> i32;
    fn IOObjectConformsTo(object: u32, class: *const c_char) -> u32;
    fn IORegistryEntryCreateCFProperties(
        entry: u32,
        properties: *mut CFRef,
        allocator: CFRef,
        opts: u32,
    ) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(allocator: CFRef, value: *const c_char, encoding: u32) -> CFRef;
    fn CFDictionaryGetValue(dictionary: CFRef, key: CFRef) -> CFRef;
    fn CFGetTypeID(value: CFRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: CFRef, kind: isize, value: *mut i64) -> u8;
    fn CFEqual(a: CFRef, b: CFRef) -> u8;
    fn CFRelease(value: CFRef);
    static kCFBooleanTrue: CFRef;
}

pub(super) struct IoObject(u32);

// IOKit arms (and re-arms) a matching notification only after the iterator
// has been drained. Release each service immediately, including at startup.
fn drain(iter: u32) -> bool {
    let mut found = false;
    loop {
        let entry = unsafe { IOIteratorNext(iter) };
        if entry == 0 {
            return found;
        }
        drop(IoObject(entry));
        found = true;
    }
}

unsafe extern "C" fn link_changed(context: *mut c_void, iter: u32) {
    if drain(iter) {
        // The power registration owns this sender until its queue is drained.
        let sender = unsafe { &*context.cast::<super::mpsc::Sender<super::PowerEvent>>() };
        let _ = sender.send(super::PowerEvent::TransportChanged);
    }
}

pub(super) fn subscribe(registration: &mut super::PowerEventRegistration) -> super::AppResult<()> {
    for kind in [c"IOServiceTerminate", c"IOServicePublish"] {
        let matching = unsafe { IOServiceMatching(c"IOPortTransportStateDisplayPort".as_ptr()) };
        let mut iter = 0;
        if matching.is_null()
            || unsafe {
                IOServiceAddMatchingNotification(
                    registration.notification_port,
                    kind.as_ptr(),
                    matching,
                    link_changed,
                    registration.sender.cast(),
                    &mut iter,
                )
            } != 0
            || iter == 0
        {
            return Err("could not subscribe to DisplayPort changes".into());
        }
        registration.links.push(IoObject(iter));
        drain(iter);
    }
    Ok(())
}

impl IoObject {
    fn properties(&self) -> Option<Value> {
        let mut properties = ptr::null();
        if unsafe { IORegistryEntryCreateCFProperties(self.0, &mut properties, ptr::null(), 0) }
            != 0
            || properties.is_null()
        {
            return None;
        }
        Some(Value(properties))
    }

    fn has_active_cio_parent(&self) -> bool {
        let mut parent = 0;
        if unsafe { IORegistryEntryGetParentEntry(self.0, c"IOService".as_ptr(), &mut parent) } != 0
            || parent == 0
        {
            return false;
        }
        let parent = IoObject(parent);
        let cio = unsafe { IOObjectConformsTo(parent.0, c"IOPortTransportStateCIO".as_ptr()) != 0 };
        cio && parent.properties().is_some_and(|p| {
            p.get(c"Active") == unsafe { kCFBooleanTrue }
                && p.text_is(c"TransportTypeDescription", c"CIO")
        })
    }
}

impl Drop for IoObject {
    fn drop(&mut self) {
        unsafe { IOObjectRelease(self.0) };
    }
}

struct Value(CFRef);
impl Drop for Value {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

impl Value {
    fn string(s: &CStr) -> Option<Self> {
        // All callers pass ASCII literals. kCFStringEncodingASCII = 0x0600.
        let key = unsafe { CFStringCreateWithCString(ptr::null(), s.as_ptr(), 0x0600) };
        if key.is_null() { None } else { Some(Self(key)) }
    }

    fn get(&self, key: &CStr) -> CFRef {
        Value::string(key).map_or(ptr::null(), |key| unsafe {
            CFDictionaryGetValue(self.0, key.0)
        })
    }

    fn text_is(&self, key: &CStr, expected: &CStr) -> bool {
        let raw = self.get(key);
        !raw.is_null() && Value::string(expected).is_some_and(|s| unsafe { CFEqual(raw, s.0) != 0 })
    }

    fn number(&self, key: &CStr) -> u32 {
        let raw = self.get(key);
        let mut value = 0i64;
        // kCFNumberSInt64Type = 4. Missing or invalid properties cannot prove a link.
        if !raw.is_null()
            && unsafe {
                CFGetTypeID(raw) == CFNumberGetTypeID() && CFNumberGetValue(raw, 4, &mut value) != 0
            }
        {
            u32::try_from(value).unwrap_or(0)
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Port {
    pub(super) entry: u64,
    pub(super) serial: u32,
    pub(super) active: bool,
    pub(super) high: bool,
    pub(super) source: bool,
    pub(super) tunneled: bool,
    pub(super) sinks: u32,
    pub(super) lanes: u32,
    pub(super) rate: u32,
}

impl Port {
    fn trained_sink(self) -> bool {
        self.active
            && self.high
            && self.sinks == 1
            && self.lanes > 0
            && self.rate > 0
            && self.serial != 0
            && self.serial != u32::MAX
    }

    pub(super) fn trained_source(self) -> bool {
        (self.source || self.tunneled) && self.trained_sink()
    }

    // A Thunderbolt DP tunnel may publish Unknown while driving the panel.
    // Preserve that distinction for callers requiring explicit source evidence.
    fn check_tunnel(&mut self, unknown: bool, active_cio_parent: impl FnOnce() -> bool) {
        self.tunneled = unknown && !self.source && self.trained_sink() && active_cio_parent();
    }
}

pub(super) fn ports() -> Option<Vec<Port>> {
    let matching = unsafe { IOServiceMatching(c"IOPortTransportStateDisplayPort".as_ptr()) };
    let mut iter = 0;
    // IOServiceGetMatchingServices consumes the dictionary, including on failure.
    if matching.is_null()
        || unsafe { IOServiceGetMatchingServices(0, matching, &mut iter) } != 0
        || iter == 0
    {
        return None;
    }
    let iter = IoObject(iter);
    let mut ports = Vec::new();
    loop {
        let next = unsafe { IOIteratorNext(iter.0) };
        if next == 0 {
            break;
        }
        let entry = IoObject(next);
        let mut id = 0;
        if unsafe { IORegistryEntryGetRegistryEntryID(entry.0, &mut id) } != 0 {
            return None;
        }
        let properties = entry.properties()?;
        let mut port = Port {
            entry: id,
            serial: properties.number(c"SerialNumber"),
            active: properties.get(c"Active") == unsafe { kCFBooleanTrue },
            high: properties.text_is(c"HPD_StateDescription", c"High"),
            source: properties.text_is(c"RoleDescription", c"Source"),
            tunneled: false,
            sinks: properties.number(c"SinkCount"),
            lanes: properties.number(c"LaneCount"),
            rate: properties.number(c"LinkRate"),
        };
        port.check_tunnel(properties.text_is(c"RoleDescription", c"Unknown"), || {
            entry.has_active_cio_parent()
        });
        ports.push(port);
    }
    (unsafe { IOIteratorIsValid(iter.0) } != 0).then_some(ports)
}

/// Invalidate a settled layout even if CoreGraphics missed a notification.
/// This weaker signal never authorizes disabling a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ActivityHint {
    pub(super) entry: u64,
    pub(super) serial: u32,
    pub(super) trained: bool,
}

pub(super) fn activity_hint() -> Option<Vec<ActivityHint>> {
    let mut active: Vec<_> = ports()?
        .into_iter()
        .filter(|p| p.active && p.high)
        .map(|p| ActivityHint {
            entry: p.entry,
            serial: p.serial,
            trained: p.trained_source(),
        })
        .collect();
    active.sort_unstable();
    Some(active)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_role_requires_an_active_cio_parent_and_a_fully_trained_sink() {
        let mut tunnel = Port {
            entry: 17,
            serial: 106901,
            active: true,
            high: true,
            source: false,
            tunneled: false,
            sinks: 1,
            lanes: 4,
            rate: 3,
        };
        tunnel.check_tunnel(false, || panic!("explicit other role queried parent"));
        assert!(!tunnel.trained_source());
        tunnel.check_tunnel(true, || false);
        assert!(!tunnel.trained_source());
        tunnel.check_tunnel(true, || true);
        assert!(!tunnel.source && tunnel.tunneled);
        assert!(tunnel.trained_source());
        for mut invalid in [
            Port {
                active: false,
                ..tunnel
            },
            Port {
                high: false,
                ..tunnel
            },
            Port { sinks: 0, ..tunnel },
            Port { sinks: 2, ..tunnel },
            Port { lanes: 0, ..tunnel },
            Port { rate: 0, ..tunnel },
            Port {
                serial: 0,
                ..tunnel
            },
            Port {
                serial: u32::MAX,
                ..tunnel
            },
        ] {
            invalid.check_tunnel(true, || panic!("untrained port queried parent"));
            assert!(!invalid.tunneled && !invalid.trained_source());
        }
    }
}
