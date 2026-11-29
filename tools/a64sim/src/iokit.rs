//! The IOKit registry visible to simulator processes: a headless Apple-silicon host.
//! MIG layouts follow XNU osfmk/device/device.defs; properties use OSSerialize's binary format.

use std::borrow::Cow;

const NOT_FOUND: u32 = 0xe000_02f0;
const NO_RESOURCES: u32 = 0xe000_02be;
const IPC_ERROR: u32 = 0xe000_02bf;
const BAD_ARGUMENT: u32 = 0xe000_02c2;
const UNSUPPORTED: u32 = 0xe000_02c7;
// The comparison host's firmware sales region is TA/A, padded to 32 bytes.
const REGION_INFO: [u8; 32] = {
    let mut data = [0; 32];
    data[0] = b'T'; data[1] = b'A'; data[2] = b'/'; data[3] = b'A';
    data
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Node { Platform, Nvram, Power, Product }

impl Node {
    pub fn class(self) -> &'static str {
        match self {
            Self::Platform => "IOPlatformExpertDevice", Self::Nvram => "IODTNVRAM",
            Self::Power => "IOPMrootDomain", Self::Product => "IOPlatformDevice",
        }
    }
    pub fn index(self) -> usize { self as usize + 1 }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Object {
    Master,
    Node(Node),
    Iterator { node: Option<Node>, consumed: bool },
    Connection { node: Node, closed: bool },
    Notification { node: Option<Node>, consumed: bool },
}

pub enum Reply {
    Error(u32),
    Success,
    U64(u64),
    Bool(bool),
    Text(&'static str),
    Port(Option<Object>),
    Connection(Option<Object>, u32),
    Bytes(Cow<'static, [u8]>),
    Properties { data: Vec<u8>, buffer: Option<(u64, u64)> },
}

#[derive(Default)]
pub struct Registry { udid: String, serial: String }

impl Registry {
    pub fn configure(&mut self, udid: &str) {
        self.udid = udid.to_string();
        self.serial = udid.chars().filter(|&c| c != '-').take(12).collect();
    }

    pub fn request(&self, object: &mut Object, id: u32, bytes: &[u8]) -> Reply {
        use Reply::*;
        let mut at = 32;
        match id {
            2877 if *object == Object::Master => U64(20210810), // IOKIT_SERVER_VERSION
            2800 => Text(match *object {
                Object::Node(node) => node.class(), Object::Iterator { .. } => "IOUserIterator",
                Object::Notification { .. } => "IOServiceUserNotification",
                Object::Connection { .. } => "RootDomainUserClient",
                Object::Master => return Error(BAD_ARGUMENT),
            }),
            2801 => match cstring(bytes, &mut at) {
                Some(name) => Bool(matches!(*object, Object::Node(node) if name == node.class() || name == "IORegistryEntry" || name == "IOService" || name == "OSObject")),
                None => Error(BAD_ARGUMENT),
            },
            2802 => match object {
                Object::Iterator { node, consumed } | Object::Notification { node, consumed } => {
                    let next = if *consumed { None } else { *node };
                    *consumed = true;
                    Port(next.map(crate::iokit::Object::Node))
                }
                _ => Error(BAD_ARGUMENT),
            },
            2803 => match object {
                Object::Iterator { consumed, .. } => { *consumed = false; Success }
                // Notifications are drained once; resetting does not publish existing services again.
                Object::Notification { .. } => Success,
                _ => Error(BAD_ARGUMENT),
            },
            2834 => match object {
                Object::Iterator { .. } | Object::Notification { .. } => Bool(true), _ => Error(BAD_ARGUMENT),
            },
            // The modern kernel deliberately rejects the obsolete XML matching RPCs.
            2804 | 2873 | 2868 => Error(UNSUPPORTED),
            2809 if *object == Object::Master => match cstring(bytes, &mut at) {
                Some(path) => Port(path_node(path).map(crate::iokit::Object::Node)),
                None => Error(BAD_ARGUMENT),
            },
            2880 | 2881 if *object == Object::Master => {
                let Some(length) = word(bytes, 32) else { return Error(BAD_ARGUMENT) };
                let Some(data) = bytes.get(36..36 + length as usize) else { return Error(BAD_ARGUMENT) };
                let node = matching(data);
                if id == 2880 {
                    node.map_or(Error(NOT_FOUND), |n| Port(Some(crate::iokit::Object::Node(n))))
                } else { Port(Some(crate::iokit::Object::Iterator { node, consumed: false })) }
            }
            2884 if *object == Object::Master => {
                // One wake-port descriptor precedes NDR and the variable notification CString.
                at = 48;
                let Some(kind) = cstring(bytes, &mut at) else { return Error(BAD_ARGUMENT) };
                let Some(length) = word(bytes, at) else { return Error(BAD_ARGUMENT) };
                at += 4;
                let Some(data) = bytes.get(at..at + length as usize) else { return Error(BAD_ARGUMENT) };
                at = (at + length as usize).next_multiple_of(4);
                if !async_reference(bytes, at) { return Error(BAD_ARGUMENT) }
                let node = match kind {
                    "IOServicePublish" | "IOServiceFirstPublish" | "IOServiceMatched" | "IOServiceFirstMatch" => matching(data),
                    "IOServiceTerminate" | "IOServiceWillTerminate" => None,
                    _ => return Error(UNSUPPORTED),
                };
                Port(Some(crate::iokit::Object::Notification { node, consumed: false }))
            }
            2869 if *object == Object::Node(Node::Power) => {
                at = 48;
                if cstring(bytes, &mut at).is_none() || !async_reference(bytes, at) { return Error(BAD_ARGUMENT) }
                Port(Some(crate::iokit::Object::Notification { node: None, consumed: false }))
            }
            2862 => {
                let crate::iokit::Object::Node(node) = *object else { return Error(BAD_ARGUMENT) };
                // Task and OOL properties descriptors precede NDR.
                let (Some(kind), Some(properties)) = (word(bytes, 64), word(bytes, 76)) else { return Error(BAD_ARGUMENT) };
                if properties != 0 { return Error(UNSUPPORTED) }
                if node == Node::Power && kind == 0 {
                    Connection(Some(crate::iokit::Object::Connection { node, closed: false }), 0)
                } else { Connection(None, BAD_ARGUMENT) }
            }
            2816 => match object {
                crate::iokit::Object::Connection { closed, .. } => { *closed = true; Success }
                _ => Error(BAD_ARGUMENT),
            },
            2817 => match *object {
                crate::iokit::Object::Connection { .. } => Error(UNSUPPORTED),
                _ => Error(BAD_ARGUMENT),
            },
            2812 => {
                let crate::iokit::Object::Node(node) = *object else { return Error(BAD_ARGUMENT) };
                let Some(key) = cstring(bytes, &mut at) else { return Error(BAD_ARGUMENT) };
                let Some(capacity) = word(bytes, at) else { return Error(BAD_ARGUMENT) };
                let values = self.values(node);
                let Some(value) = values.as_ref().and_then(|values| property(values, key)) else { return Error(NO_RESOURCES) };
                let length = match value { Value::Text(s) => s.len() + 1, Value::Data(data) => data.len() };
                if (capacity as usize) < length { return Error(IPC_ERROR) }
                Bytes(match value {
                    Value::Data(data) => Cow::Borrowed(data),
                    Value::Text(s) => {
                        let mut data = Vec::with_capacity(length);
                        data.extend_from_slice(s.as_bytes());
                        data.push(0);
                        Cow::Owned(data)
                    }
                })
            }
            2871 => match *object {
                crate::iokit::Object::Node(node) => U64(0x1000_0000 + node.index() as u64),
                _ => Error(BAD_ARGUMENT),
            },
            2878 | 2879 | 2888 | 2889 => {
                let crate::iokit::Object::Node(node) = *object else { return Error(BAD_ARGUMENT) };
                let (plane, key, options) = if id == 2879 || id == 2889 {
                    let Some(plane) = cstring(bytes, &mut at) else { return Error(BAD_ARGUMENT) };
                    let Some(key) = cstring(bytes, &mut at) else { return Error(BAD_ARGUMENT) };
                    let Some(options) = word(bytes, at) else { return Error(BAD_ARGUMENT) };
                    at += 4;
                    (plane, Some(key), options)
                } else { ("", None, 0) };
                let buffer = if id >= 2888 {
                    let (Some(address), Some(size)) = (wide(bytes, at), wide(bytes, at + 8)) else { return Error(BAD_ARGUMENT) };
                    Some((address, size))
                } else { None };
                match self.properties(node, plane, key, options) {
                    Some(data) => Properties { data, buffer }, None => Error(NOT_FOUND),
                }
            }
            _ => Error((-303i32) as u32), // MIG_BAD_ID
        }
    }

    fn values(&self, node: Node) -> Option<[(&'static str, Value<'_>); 5]> {
        if node != Node::Platform { return None }
        assert!(!self.udid.is_empty(), "device_env initializes the IOKit host identity");
        Some([
            ("IOPlatformUUID", Value::Text(&self.udid)),
            ("IOPlatformSerialNumber", Value::Text(&self.serial)),
            ("model", Value::Data(b"Macmini9,1\0")),
            ("manufacturer", Value::Data(b"Apple Inc.\0")),
            ("region-info", Value::Data(&REGION_INFO)),
        ])
    }

    fn properties(&self, node: Node, plane: &str, key: Option<&str>, options: u32) -> Option<Vec<u8>> {
        let values = self.values(node);
        let values = values.as_ref().map_or(&[][..], |values| values.as_slice());
        let value = if let Some(key) = key {
            Some(property(values, key).or_else(|| {
                // This data belongs to a device-tree child, not the platform's own dictionary.
                (node == Node::Platform && plane == "IODeviceTree" && options == 1 && key == "ane-type")
                    .then_some(Value::Data(&[0xe0, 0, 0, 0]))
            })?)
        } else { None };
        let capacity = 4 + if let Some(value) = value { encoded_size(value) } else {
            4 + values.iter().map(|(name, value)| 4 + (name.len() + 1).next_multiple_of(4) + encoded_size(*value)).sum::<usize>()
        };
        let mut output = Vec::with_capacity(capacity);
        output.extend_from_slice(&0xd3u32.to_le_bytes());
        if let Some(value) = value {
            encode(&mut output, value, true);
        } else {
            output.extend_from_slice(&(0x8100_0000 | values.len() as u32).to_le_bytes());
            for (i, (name, value)) in values.iter().enumerate() {
                text(&mut output, 0x0800_0000, name, false);
                encode(&mut output, *value, i + 1 == values.len());
            }
        }
        Some(output)
    }
}

#[derive(Clone, Copy)]
enum Value<'a> { Text(&'a str), Data(&'static [u8]) }
fn property<'a>(values: &[(&str, Value<'a>)], key: &str) -> Option<Value<'a>> {
    values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
}
fn encoded_size(value: Value<'_>) -> usize {
    4 + match value { Value::Text(s) => (s.len() + 1).next_multiple_of(4), Value::Data(data) => data.len().next_multiple_of(4) }
}
fn encode(output: &mut Vec<u8>, value: Value<'_>, last: bool) {
    match value {
        Value::Text(s) => text(output, 0x0900_0000, s, last),
        Value::Data(data) => {
            output.extend_from_slice(&(0x0a00_0000 | if last { 0x8000_0000 } else { 0 } | data.len() as u32).to_le_bytes());
            output.extend_from_slice(data);
            output.resize(output.len().next_multiple_of(4), 0);
        }
    }
}
fn text(output: &mut Vec<u8>, kind: u32, text: &str, last: bool) {
    output.extend_from_slice(&(kind | if last { 0x8000_0000 } else { 0 } | (text.len() + 1) as u32).to_le_bytes());
    output.extend_from_slice(text.as_bytes());
    output.push(0);
    output.resize(output.len().next_multiple_of(4), 0);
}
fn word(bytes: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) }
fn wide(bytes: &[u8], at: usize) -> Option<u64> { Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)) }
fn cstring<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a str> {
    let offset = word(bytes, *at)? as usize;
    let length = word(bytes, *at + 4)? as usize;
    if offset != 0 || length == 0 { return None }
    let data = bytes.get(*at + 8..*at + 8 + length)?;
    if data.last() != Some(&0) { return None }
    *at = (*at + 8 + length).next_multiple_of(4);
    std::str::from_utf8(&data[..length - 1]).ok()
}
fn async_reference(bytes: &[u8], at: usize) -> bool {
    word(bytes, at).is_some_and(|count| count <= 8 && bytes.get(at + 4..at + 4 + count as usize * 8).is_some())
}
fn path_node(path: &str) -> Option<Node> {
    match path {
        "IOPower:/IOPowerConnection/IOPMrootDomain" => Some(Node::Power),
        "IODeviceTree:/product" => Some(Node::Product),
        _ => None,
    }
}
fn matching(data: &[u8]) -> Option<Node> {
    let mut at = 4;
    if word(data, 0)? != 0xd3 { return None }
    let dict = word(data, at)?;
    at += 4;
    if dict & 0x7f00_0000 != 0x0100_0000 || dict & 0x00ff_ffff != 1 { return None }
    let key = binary_text(data, &mut at)?;
    let value = binary_text(data, &mut at)?;
    match key {
        "IOProviderClass" => match value {
            "IOPlatformExpertDevice" => Some(Node::Platform), "IODTNVRAM" => Some(Node::Nvram),
            "IOPMrootDomain" => Some(Node::Power), _ => None,
        },
        "IOPathMatch" => path_node(value),
        _ => None,
    }
}
fn binary_text<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a str> {
    let tag = word(bytes, *at)?;
    if !matches!(tag & 0x7f00_0000, 0x0800_0000 | 0x0900_0000) { return None }
    let len = (tag & 0x00ff_ffff) as usize;
    let data = bytes.get(*at + 4..*at + 4 + len)?;
    *at = (*at + 4 + len).next_multiple_of(4);
    std::str::from_utf8(data.strip_suffix(&[0]).unwrap_or(data)).ok()
}
