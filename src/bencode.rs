use crate::error::{AppError, Result};

#[derive(Debug)]
pub enum Bencode<'a> {
    Integer(i64),
    Bytes(&'a [u8]),
    List(Vec<Bencode<'a>>),
    Dict(BencodeDict<'a>),
}

#[derive(Debug)]
pub struct BencodeDict<'a> {
    entries: Vec<(&'a [u8], Bencode<'a>)>,
    pub raw_value: &'a [u8],
}

impl<'a> Bencode<'a> {
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BencodeDict<'a>> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Bencode<'a>]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }
}

impl<'a> BencodeDict<'a> {
    pub fn get(&self, key: &[u8]) -> Option<&Bencode<'a>> {
        self.entries
            .iter()
            .find_map(|(entry_key, value)| (*entry_key == key).then_some(value))
    }

    pub fn get_int(&self, key: &[u8]) -> Option<i64> {
        self.get(key).and_then(Bencode::as_int)
    }

    pub fn get_required_bytes(&self, key: &[u8]) -> Result<&'a [u8]> {
        self.get(key).and_then(Bencode::as_bytes).ok_or_else(|| {
            AppError::InvalidBencode(format!("missing bytes field {}", display_key(key)))
        })
    }

    pub fn get_required_int(&self, key: &[u8]) -> Result<i64> {
        self.get_int(key).ok_or_else(|| {
            AppError::InvalidBencode(format!("missing integer field {}", display_key(key)))
        })
    }

    pub fn get_required_list(&self, key: &[u8]) -> Result<&[Bencode<'a>]> {
        self.get(key).and_then(Bencode::as_list).ok_or_else(|| {
            AppError::InvalidBencode(format!("missing list field {}", display_key(key)))
        })
    }

    pub fn get_required_dict(&self, key: &[u8]) -> Result<&BencodeDict<'a>> {
        self.get(key).and_then(Bencode::as_dict).ok_or_else(|| {
            AppError::InvalidBencode(format!("missing dict field {}", display_key(key)))
        })
    }
}

pub fn parse_root_dict(input: &[u8]) -> Result<BencodeDict<'_>> {
    let mut parser = ParserState::new(input);
    let root = parser.parse_root_dict()?;
    parser.ensure_complete()?;
    Ok(root)
}

pub fn parse_value_prefix(input: &[u8]) -> Result<(Bencode<'_>, usize)> {
    let mut parser = ParserState::new(input);
    let value = parser.parse_value()?;
    Ok((value, parser.pos))
}

fn display_key(key: &[u8]) -> String {
    String::from_utf8_lossy(key).into_owned()
}

struct ParserState<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> ParserState<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    fn ensure_complete(&self) -> Result<()> {
        if self.pos == self.input.len() {
            Ok(())
        } else {
            Err(AppError::InvalidBencode(
                "trailing bytes after root value".into(),
            ))
        }
    }

    fn parse_root_dict(&mut self) -> Result<BencodeDict<'a>> {
        match self.parse_value()? {
            Bencode::Dict(dict) => Ok(dict),
            _ => Err(AppError::InvalidBencode(
                "root value must be a dictionary".into(),
            )),
        }
    }

    fn parse_value(&mut self) -> Result<Bencode<'a>> {
        let value_start = self.pos;
        let next = self.peek_byte()?;
        let value = match next {
            b'i' => self.parse_integer()?,
            b'l' => self.parse_list()?,
            b'd' => self.parse_dict()?,
            b'0'..=b'9' => self.parse_bytes()?,
            _ => {
                return Err(AppError::InvalidBencode(format!(
                    "unexpected byte {} at offset {}",
                    next, self.pos
                )));
            }
        };

        match value {
            Bencode::Dict(mut dict) => {
                dict.raw_value = &self.input[value_start..self.pos];
                Ok(Bencode::Dict(dict))
            }
            other => Ok(other),
        }
    }

    fn parse_integer(&mut self) -> Result<Bencode<'a>> {
        self.expect_byte(b'i')?;
        let start = self.pos;
        while self.peek_byte()? != b'e' {
            self.pos += 1;
        }
        let end = self.pos;
        self.expect_byte(b'e')?;

        let raw = std::str::from_utf8(&self.input[start..end]).map_err(|_| {
            AppError::InvalidBencode(format!("invalid integer encoding at offset {start}"))
        })?;
        let value = raw.parse::<i64>().map_err(|_| {
            AppError::InvalidBencode(format!("invalid integer value at offset {start}"))
        })?;
        Ok(Bencode::Integer(value))
    }

    fn parse_bytes(&mut self) -> Result<Bencode<'a>> {
        let start = self.pos;
        while self.peek_byte()?.is_ascii_digit() {
            self.pos += 1;
        }
        let len_raw = std::str::from_utf8(&self.input[start..self.pos]).map_err(|_| {
            AppError::InvalidBencode(format!("invalid string length at offset {start}"))
        })?;
        self.expect_byte(b':')?;
        let len = len_raw.parse::<usize>().map_err(|_| {
            AppError::InvalidBencode(format!("invalid string length at offset {start}"))
        })?;

        let end = self.pos.checked_add(len).ok_or_else(|| {
            AppError::InvalidBencode("string length overflow while parsing bencode".into())
        })?;
        if end > self.input.len() {
            return Err(AppError::InvalidBencode(
                "unexpected end of input while reading bytes".into(),
            ));
        }

        let bytes = &self.input[self.pos..end];
        self.pos = end;
        Ok(Bencode::Bytes(bytes))
    }

    fn parse_list(&mut self) -> Result<Bencode<'a>> {
        self.expect_byte(b'l')?;
        let mut items = Vec::new();
        while self.peek_byte()? != b'e' {
            items.push(self.parse_value()?);
        }
        self.expect_byte(b'e')?;
        Ok(Bencode::List(items))
    }

    fn parse_dict(&mut self) -> Result<Bencode<'a>> {
        let dict_start = self.pos;
        self.expect_byte(b'd')?;
        let mut entries = Vec::new();

        while self.peek_byte()? != b'e' {
            let key = match self.parse_bytes()? {
                Bencode::Bytes(bytes) => bytes,
                _ => unreachable!(),
            };
            let value = self.parse_value()?;
            entries.push((key, value));
        }

        self.expect_byte(b'e')?;
        Ok(Bencode::Dict(BencodeDict {
            entries,
            raw_value: &self.input[dict_start..self.pos],
        }))
    }

    fn peek_byte(&self) -> Result<u8> {
        self.input
            .get(self.pos)
            .copied()
            .ok_or_else(|| AppError::InvalidBencode("unexpected end of input".into()))
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        let found = self.peek_byte()?;
        if found == expected {
            self.pos += 1;
            Ok(())
        } else {
            Err(AppError::InvalidBencode(format!(
                "expected byte {expected} at offset {}, found {found}",
                self.pos
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_root_dict;

    #[test]
    fn parses_nested_dictionary_fields() {
        let root = parse_root_dict(b"d3:bar4:spam3:fooi42e4:listl3:one3:twoee").unwrap();

        assert_eq!(root.get_required_bytes(b"bar").unwrap(), b"spam");
        assert_eq!(root.get_required_int(b"foo").unwrap(), 42);
        let list = root.get_required_list(b"list").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].as_bytes().unwrap(), b"one");
        assert_eq!(list[1].as_bytes().unwrap(), b"two");
    }

    #[test]
    fn rejects_non_dictionary_roots() {
        let err = parse_root_dict(b"l4:spame").unwrap_err().to_string();
        assert!(err.contains("root value must be a dictionary"));
    }

    #[test]
    fn rejects_trailing_bytes() {
        let err = parse_root_dict(b"d3:foo3:barejunk")
            .unwrap_err()
            .to_string();
        assert!(err.contains("trailing bytes"));
    }

    #[test]
    fn rejects_truncated_bytestrings() {
        let err = parse_root_dict(b"d3:foo5:bare").unwrap_err().to_string();
        assert!(err.contains("unexpected end of input"));
    }

    #[test]
    fn reports_missing_required_fields() {
        let root = parse_root_dict(b"d3:foo3:bare").unwrap();
        let err = root.get_required_int(b"missing").unwrap_err().to_string();
        assert!(err.contains("missing integer field missing"));
    }
}
