//! Messages on the pipes: a kind, a number that pairs an answer with its question, and bytes.

use std::io::{Read, Write};

/// Larger than any plugin state worth keeping; a length past it means the pipe carries something else.
const MAX_BYTES: u32 = 512 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// The plugin process: loaded, with the description.
    Ready = 1,
    /// Answers.
    Ok,
    Failed,
    /// Questions.
    Prepare,
    Offline,
    Load,
    Save,
    Open,
    Close,
    Aside,
    Text,
    FromText,
    SetParam,
    Idle,
    /// News from the plugin process.
    Edit,
    Closed,
    Dirty,
}

const KINDS: [Kind; 17] = [
    Kind::Ready,
    Kind::Ok,
    Kind::Failed,
    Kind::Prepare,
    Kind::Offline,
    Kind::Load,
    Kind::Save,
    Kind::Open,
    Kind::Close,
    Kind::Aside,
    Kind::Text,
    Kind::FromText,
    Kind::SetParam,
    Kind::Idle,
    Kind::Edit,
    Kind::Closed,
    Kind::Dirty,
];

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: Kind,
    pub number: u32,
    pub body: Vec<u8>,
}

pub fn send(to: &mut impl Write, kind: Kind, number: u32, body: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(body.len()).ok().filter(|n| *n <= MAX_BYTES).ok_or_else(|| std::io::Error::other("message too long"))?;
    let mut head = Vec::with_capacity(9 + body.len().min(4096));
    head.push(kind as u8);
    head.extend(number.to_le_bytes());
    head.extend(len.to_le_bytes());
    to.write_all(&head)?;
    to.write_all(body)?;
    to.flush()
}

pub fn receive(from: &mut impl Read) -> std::io::Result<Message> {
    let (mut kind, mut number, mut len) = ([0u8; 1], [0u8; 4], [0u8; 4]);
    from.read_exact(&mut kind)?;
    from.read_exact(&mut number)?;
    from.read_exact(&mut len)?;
    let kind = KINDS.into_iter().find(|k| *k as u8 == kind[0]).ok_or_else(|| std::io::Error::other("unknown message"))?;
    let len = u32::from_le_bytes(len);
    if len > MAX_BYTES {
        return Err(std::io::Error::other("message too long"));
    }
    let mut body = Vec::new();
    // Grows with what arrives, not with what the other side claims.
    if from.take(u64::from(len)).read_to_end(&mut body)? != len as usize {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Message { kind, number: u32::from_le_bytes(number), body })
}

#[cfg(test)]
mod tests {
    use super::{Kind, Message, receive, send};

    #[test]
    fn messages_come_back_and_nonsense_is_refused() {
        let mut pipe = Vec::new();
        send(&mut pipe, Kind::Load, 7, &[1, 2, 3]).unwrap();
        send(&mut pipe, Kind::Dirty, 0, &[]).unwrap();
        let mut from = pipe.as_slice();
        assert_eq!(receive(&mut from).unwrap(), Message { kind: Kind::Load, number: 7, body: vec![1, 2, 3] });
        assert_eq!(receive(&mut from).unwrap().kind, Kind::Dirty);
        assert!(receive(&mut from).is_err());
        assert!(receive(&mut [99u8, 0, 0, 0, 0, 0, 0, 0, 0].as_slice()).is_err());
        // It claims 4 GB, then 5 bytes that never come.
        assert!(receive(&mut [1u8, 0, 0, 0, 0, 255, 255, 255, 255].as_slice()).is_err());
        assert!(receive(&mut [1u8, 0, 0, 0, 0, 5, 0, 0, 0, 1].as_slice()).is_err());
    }
}
