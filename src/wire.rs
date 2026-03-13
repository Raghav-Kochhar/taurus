use std::io::{self, Read, Write};

use crate::error::{AppError, Result};

const PSTR: &[u8] = b"BitTorrent protocol";
const HANDSHAKE_LEN: usize = 68;

#[derive(Debug, Clone, Copy)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Message {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(Vec<u8>),
    Request {
        index: u32,
        begin: u32,
        length: u32,
    },
    Piece {
        index: u32,
        begin: u32,
        block: Vec<u8>,
    },
    Cancel {
        index: u32,
        begin: u32,
        length: u32,
    },
    Port(u16),
    Extended {
        ext_id: u8,
        payload: Vec<u8>,
    },
}

impl Handshake {
    pub fn new(info_hash: [u8; 20], peer_id: [u8; 20]) -> Self {
        let mut reserved = [0; 8];
        reserved[5] |= 0x10;
        Self {
            reserved,
            info_hash,
            peer_id,
        }
    }

    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<()> {
        let mut bytes = [0_u8; HANDSHAKE_LEN];
        bytes[0] = PSTR.len() as u8;
        bytes[1..20].copy_from_slice(PSTR);
        bytes[20..28].copy_from_slice(&self.reserved);
        bytes[28..48].copy_from_slice(&self.info_hash);
        bytes[48..68].copy_from_slice(&self.peer_id);
        writer
            .write_all(&bytes)
            .map_err(|err| AppError::InvalidTorrent(format!("failed to write handshake: {err}")))?;
        Ok(())
    }

    pub fn read_from<R: Read>(reader: &mut R) -> Result<Self> {
        let mut bytes = [0_u8; HANDSHAKE_LEN];
        reader.read_exact(&mut bytes).map_err(map_io_as_bencode)?;

        if bytes[0] as usize != PSTR.len() || &bytes[1..20] != PSTR {
            return Err(AppError::InvalidBencode(
                "peer returned invalid BitTorrent handshake header".into(),
            ));
        }

        let mut reserved = [0_u8; 8];
        reserved.copy_from_slice(&bytes[20..28]);
        let mut info_hash = [0_u8; 20];
        info_hash.copy_from_slice(&bytes[28..48]);
        let mut peer_id = [0_u8; 20];
        peer_id.copy_from_slice(&bytes[48..68]);

        Ok(Self {
            reserved,
            info_hash,
            peer_id,
        })
    }
}

impl Message {
    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<()> {
        match self {
            Self::KeepAlive => write_frame(writer, None, &[]),
            Self::Choke => write_frame(writer, Some(0), &[]),
            Self::Unchoke => write_frame(writer, Some(1), &[]),
            Self::Interested => write_frame(writer, Some(2), &[]),
            Self::NotInterested => write_frame(writer, Some(3), &[]),
            Self::Have(index) => write_frame(writer, Some(4), &index.to_be_bytes()),
            Self::Bitfield(bitfield) => write_frame(writer, Some(5), bitfield),
            Self::Request {
                index,
                begin,
                length,
            } => {
                let mut payload = Vec::with_capacity(12);
                payload.extend_from_slice(&index.to_be_bytes());
                payload.extend_from_slice(&begin.to_be_bytes());
                payload.extend_from_slice(&length.to_be_bytes());
                write_frame(writer, Some(6), &payload)
            }
            Self::Piece {
                index,
                begin,
                block,
            } => {
                let mut payload = Vec::with_capacity(8 + block.len());
                payload.extend_from_slice(&index.to_be_bytes());
                payload.extend_from_slice(&begin.to_be_bytes());
                payload.extend_from_slice(block);
                write_frame(writer, Some(7), &payload)
            }
            Self::Cancel {
                index,
                begin,
                length,
            } => {
                let mut payload = Vec::with_capacity(12);
                payload.extend_from_slice(&index.to_be_bytes());
                payload.extend_from_slice(&begin.to_be_bytes());
                payload.extend_from_slice(&length.to_be_bytes());
                write_frame(writer, Some(8), &payload)
            }
            Self::Port(port) => write_frame(writer, Some(9), &port.to_be_bytes()),
            Self::Extended { ext_id, payload } => {
                let mut framed = Vec::with_capacity(1 + payload.len());
                framed.push(*ext_id);
                framed.extend_from_slice(payload);
                write_frame(writer, Some(20), &framed)
            }
        }
    }

    pub fn read_from<R: Read>(reader: &mut R) -> Result<Self> {
        let mut len_buf = [0_u8; 4];
        reader.read_exact(&mut len_buf).map_err(map_io_as_bencode)?;
        let len = u32::from_be_bytes(len_buf);
        if len == 0 {
            return Ok(Self::KeepAlive);
        }

        let payload_len = len as usize;
        let mut payload = vec![0_u8; payload_len];
        reader.read_exact(&mut payload).map_err(map_io_as_bencode)?;
        let id = payload[0];
        let body = &payload[1..];

        match id {
            0 if body.is_empty() => Ok(Self::Choke),
            1 if body.is_empty() => Ok(Self::Unchoke),
            2 if body.is_empty() => Ok(Self::Interested),
            3 if body.is_empty() => Ok(Self::NotInterested),
            4 => Ok(Self::Have(read_u32(body, "have")?)),
            5 => Ok(Self::Bitfield(body.to_vec())),
            6 => {
                ensure_exact_len(body, 12, "request")?;
                Ok(Self::Request {
                    index: read_u32(&body[0..4], "request.index")?,
                    begin: read_u32(&body[4..8], "request.begin")?,
                    length: read_u32(&body[8..12], "request.length")?,
                })
            }
            7 => {
                ensure_min_len(body, 8, "piece")?;
                Ok(Self::Piece {
                    index: read_u32(&body[0..4], "piece.index")?,
                    begin: read_u32(&body[4..8], "piece.begin")?,
                    block: body[8..].to_vec(),
                })
            }
            8 => {
                ensure_exact_len(body, 12, "cancel")?;
                Ok(Self::Cancel {
                    index: read_u32(&body[0..4], "cancel.index")?,
                    begin: read_u32(&body[4..8], "cancel.begin")?,
                    length: read_u32(&body[8..12], "cancel.length")?,
                })
            }
            9 => Ok(Self::Port(read_u16(body, "port")?)),
            20 => {
                ensure_min_len(body, 1, "extended")?;
                Ok(Self::Extended {
                    ext_id: body[0],
                    payload: body[1..].to_vec(),
                })
            }
            _ => Err(AppError::InvalidBencode(format!(
                "unknown or malformed peer message id {id}"
            ))),
        }
    }
}

fn read_u32(bytes: &[u8], field: &str) -> Result<u32> {
    ensure_exact_len(bytes, 4, field)?;
    Ok(u32::from_be_bytes(
        bytes.try_into().expect("length checked"),
    ))
}

fn read_u16(bytes: &[u8], field: &str) -> Result<u16> {
    ensure_exact_len(bytes, 2, field)?;
    Ok(u16::from_be_bytes(
        bytes.try_into().expect("length checked"),
    ))
}

fn ensure_min_len(bytes: &[u8], min_len: usize, field: &str) -> Result<()> {
    if bytes.len() < min_len {
        return Err(AppError::InvalidBencode(format!(
            "{field} payload must be at least {min_len} bytes"
        )));
    }
    Ok(())
}

fn ensure_exact_len(bytes: &[u8], len: usize, field: &str) -> Result<()> {
    if bytes.len() != len {
        return Err(AppError::InvalidBencode(format!(
            "{field} payload must be exactly {len} bytes"
        )));
    }
    Ok(())
}

fn map_io_as_bencode(err: io::Error) -> AppError {
    AppError::InvalidBencode(format!("peer I/O failed: {err}"))
}

fn write_frame<W: Write>(writer: &mut W, id: Option<u8>, payload: &[u8]) -> Result<()> {
    let len = payload.len() + usize::from(id.is_some());
    let frame_len = u32::try_from(len)
        .map_err(|_| AppError::InvalidBencode("peer frame too large to encode".into()))?;
    writer
        .write_all(&frame_len.to_be_bytes())
        .map_err(map_io_as_bencode)?;
    if let Some(id) = id {
        writer.write_all(&[id]).map_err(map_io_as_bencode)?;
    }
    writer.write_all(payload).map_err(map_io_as_bencode)?;
    writer.flush().map_err(map_io_as_bencode)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{Handshake, Message};

    #[test]
    fn handshake_round_trips() {
        let handshake = Handshake::new([1; 20], [2; 20]);
        let mut buffer = Vec::new();
        handshake.write_to(&mut buffer).unwrap();

        let decoded = Handshake::read_from(&mut Cursor::new(buffer)).unwrap();
        assert_eq!(decoded.info_hash, [1; 20]);
        assert_eq!(decoded.peer_id, [2; 20]);
    }

    #[test]
    fn message_round_trips() {
        let messages = vec![
            Message::KeepAlive,
            Message::Interested,
            Message::Have(7),
            Message::Bitfield(vec![0b1010_0000]),
            Message::Request {
                index: 1,
                begin: 2,
                length: 3,
            },
            Message::Piece {
                index: 4,
                begin: 5,
                block: vec![6, 7, 8],
            },
            Message::Cancel {
                index: 9,
                begin: 10,
                length: 11,
            },
            Message::Port(6881),
            Message::Extended {
                ext_id: 3,
                payload: b"d1:ai1ee".to_vec(),
            },
        ];

        for message in messages {
            let mut buffer = Vec::new();
            message.write_to(&mut buffer).unwrap();
            let decoded = Message::read_from(&mut Cursor::new(buffer)).unwrap();
            match (message, decoded) {
                (Message::KeepAlive, Message::KeepAlive)
                | (Message::Interested, Message::Interested) => {}
                (Message::Have(expected), Message::Have(actual)) => assert_eq!(expected, actual),
                (Message::Bitfield(expected), Message::Bitfield(actual)) => {
                    assert_eq!(expected, actual)
                }
                (
                    Message::Extended {
                        ext_id: expected_ext_id,
                        payload: expected_payload,
                    },
                    Message::Extended {
                        ext_id: actual_ext_id,
                        payload: actual_payload,
                    },
                ) => assert_eq!(
                    (expected_ext_id, expected_payload),
                    (actual_ext_id, actual_payload)
                ),
                (
                    Message::Request {
                        index: ei,
                        begin: eb,
                        length: el,
                    },
                    Message::Request {
                        index: ai,
                        begin: ab,
                        length: al,
                    },
                ) => assert_eq!((ei, eb, el), (ai, ab, al)),
                (
                    Message::Piece {
                        index: ei,
                        begin: eb,
                        block: eblock,
                    },
                    Message::Piece {
                        index: ai,
                        begin: ab,
                        block: ablock,
                    },
                ) => assert_eq!((ei, eb, eblock), (ai, ab, ablock)),
                (
                    Message::Cancel {
                        index: ei,
                        begin: eb,
                        length: el,
                    },
                    Message::Cancel {
                        index: ai,
                        begin: ab,
                        length: al,
                    },
                ) => assert_eq!((ei, eb, el), (ai, ab, al)),
                (Message::Port(expected), Message::Port(actual)) => assert_eq!(expected, actual),
                other => panic!("mismatch: {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_malformed_request_payload() {
        let bytes = [0, 0, 0, 5, 6, 0, 0, 0, 1];
        let err = Message::read_from(&mut Cursor::new(bytes))
            .unwrap_err()
            .to_string();
        assert!(err.contains("request payload"));
    }

    #[test]
    fn rejects_unknown_message_id() {
        let bytes = [0, 0, 0, 1, 99];
        let err = Message::read_from(&mut Cursor::new(bytes))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown or malformed"));
    }
}
