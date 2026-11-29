//! Short text of a callback's argument, for the message of its failure.
//!
//! The text is read from the received bytes with the state's type
//! description, so state types need no `Debug`. It reads like `Debug` output
//! and is shortened with the limits the Python server uses.

use std::fmt::Write;

use serde::Deserialize;

use crate::typed::{ObjectType, VariantFields};

/// Characters of a string shown.
const MAX_STRING: usize = 40;
/// Items shown of a list, a vector or a tuple.
const MAX_ITEMS: usize = 6;
/// Entries shown of a map.
const MAX_ENTRIES: usize = 4;
/// Levels of nested structs, enums with data and collections whose contents
/// are shown.
const MAX_LEVEL: usize = 2;
/// Characters of the whole text.
const MAX_TEXT: usize = 100;
/// Marks what was left out.
const ELLIPSIS: char = '…';

/// The text of the value of `object_type` encoded in `data`, or `None` if
/// `data` is not exactly one such value.
pub(super) fn argument_text(object_type: &ObjectType, data: &[u8]) -> Option<String> {
    let mut reader = Reader {
        data,
        text: String::new(),
    };
    reader.value(object_type, MAX_LEVEL, true)?;
    if !reader.data.is_empty() {
        return None;
    }
    Some(shorten(reader.text))
}

/// `text` cut to [`MAX_TEXT`] characters.
fn shorten(mut text: String) -> String {
    if text.chars().nth(MAX_TEXT).is_some() {
        let cut = text
            .char_indices()
            .nth(MAX_TEXT - 1)
            .map_or(0, |(index, _)| index);
        text.truncate(cut);
        text.push(ELLIPSIS);
    }
    text
}

/// Reads values from the front of `data` and writes the shown ones to `text`.
struct Reader<'a> {
    data: &'a [u8],
    text: String,
}

impl<'a> Reader<'a> {
    fn take<T: Deserialize<'a>>(&mut self) -> Option<T> {
        let (value, rest) = postcard::take_from_bytes(self.data).ok()?;
        self.data = rest;
        Some(value)
    }

    fn write(&mut self, show: bool, value: impl std::fmt::Display) {
        if show {
            let _ = write!(self.text, "{value}");
        }
    }

    fn push(&mut self, show: bool, text: &str) {
        if show {
            self.text.push_str(text);
        }
    }

    /// Reads one value of `object_type`, writing it if `show`. `level` is how
    /// many more levels of containers show their contents.
    fn value(&mut self, object_type: &ObjectType, level: usize, show: bool) -> Option<()> {
        match object_type {
            ObjectType::U8 => self.number::<u8>(show),
            ObjectType::U16 => self.number::<u16>(show),
            ObjectType::U32 => self.number::<u32>(show),
            ObjectType::U64 => self.number::<u64>(show),
            ObjectType::I8 => self.number::<i8>(show),
            ObjectType::I16 => self.number::<i16>(show),
            ObjectType::I32 => self.number::<i32>(show),
            ObjectType::I64 => self.number::<i64>(show),
            ObjectType::F32 => {
                let value: f32 = self.take()?;
                self.write(show, format_args!("{value:?}"));
                Some(())
            }
            ObjectType::F64 => {
                let value: f64 = self.take()?;
                self.write(show, format_args!("{value:?}"));
                Some(())
            }
            ObjectType::Bool => self.number::<bool>(show),
            ObjectType::String => {
                let value: &str = self.take()?;
                if show {
                    self.string(value);
                }
                Some(())
            }
            ObjectType::Empty => {
                self.push(show, "()");
                Some(())
            }
            ObjectType::Enum(_, variants) => {
                let index: u32 = self.take()?;
                let (name, _) = variants.get(index as usize)?;
                self.push(show, name);
                Some(())
            }
            ObjectType::Option(inner) => match self.take::<u8>()? {
                0 => {
                    self.push(show, "None");
                    Some(())
                }
                1 => {
                    self.push(show, "Some(");
                    self.value(inner, level, show)?;
                    self.push(show, ")");
                    Some(())
                }
                _ => None,
            },
            ObjectType::Struct(name, fields) => {
                self.push(show, name);
                self.fields(fields, level, show)
            }
            ObjectType::Tuple(items) => {
                self.push(show, "(");
                let count = items.len() as u64;
                self.items(
                    ")",
                    count,
                    MAX_ITEMS,
                    level,
                    show,
                    false,
                    |reader, index, level, show| reader.value(&items[index as usize], level, show),
                )?;
                if show && count == 1 && level > 0 {
                    // As `Debug` writes a tuple of one, `(1,)`.
                    self.text.insert(self.text.len() - 1, ',');
                }
                Some(())
            }
            ObjectType::List(size, item) => {
                self.push(show, "[");
                self.items(
                    "]",
                    u64::from(*size),
                    MAX_ITEMS,
                    level,
                    show,
                    true,
                    |reader, _, level, show| reader.value(item, level, show),
                )
            }
            ObjectType::Vec(item) => {
                let count: u64 = self.take()?;
                self.push(show, "[");
                self.items(
                    "]",
                    count,
                    MAX_ITEMS,
                    level,
                    show,
                    true,
                    |reader, _, level, show| reader.value(item, level, show),
                )
            }
            ObjectType::Map(key, value) => {
                let count: u64 = self.take()?;
                self.push(show, "{");
                self.items(
                    "}",
                    count,
                    MAX_ENTRIES,
                    level,
                    show,
                    true,
                    |reader, _, level, show| {
                        reader.value(key, level, show)?;
                        reader.push(show, ": ");
                        reader.value(value, level, show)
                    },
                )
            }
            ObjectType::DataEnum(_, variants) => {
                let index: u32 = self.take()?;
                let (name, fields) = variants.get(index as usize)?;
                self.push(show, name);
                match fields {
                    VariantFields::Unit => Some(()),
                    VariantFields::Named(fields) => self.fields(fields, level, show),
                    VariantFields::Tuple(items) => {
                        self.push(show, "(");
                        let count = items.len() as u64;
                        self.items(
                            ")",
                            count,
                            usize::MAX,
                            level,
                            show,
                            false,
                            |reader, index, level, show| {
                                reader.value(&items[index as usize], level, show)
                            },
                        )
                    }
                }
            }
        }
    }

    fn number<T: Deserialize<'a> + std::fmt::Display>(&mut self, show: bool) -> Option<()> {
        let value: T = self.take()?;
        self.write(show, value);
        Some(())
    }

    /// Writes `value` quoted and escaped as `Debug` does, cut to
    /// [`MAX_STRING`] characters.
    fn string(&mut self, value: &str) {
        match value.char_indices().nth(MAX_STRING) {
            Some((end, _)) => {
                let _ = write!(self.text, "{:?}", &value[..end]);
                // Before the closing quote.
                self.text.pop();
                self.text.push(ELLIPSIS);
                self.text.push('"');
            }
            None => {
                let _ = write!(self.text, "{value:?}");
            }
        }
    }

    /// Reads the named fields of a struct or a variant, after its name.
    fn fields(&mut self, fields: &[(String, ObjectType)], level: usize, show: bool) -> Option<()> {
        if fields.is_empty() {
            return Some(());
        }
        self.push(show, " { ");
        let count = fields.len() as u64;
        self.items(
            " }",
            count,
            usize::MAX,
            level,
            show,
            false,
            |reader, index, level, show| {
                let (name, field_type) = &fields[index as usize];
                reader.push(show, name);
                reader.push(show, ": ");
                reader.value(field_type, level, show)
            },
        )
    }

    /// Reads the `count` items of a container whose opening was written,
    /// showing the first `limit` of them if the container shows its contents,
    /// and writes `close`. `uniform` tells that all items have one type, as in
    /// a list, a vector or a map, and not each its own, as in a tuple.
    #[allow(clippy::too_many_arguments)]
    fn items(
        &mut self,
        close: &str,
        count: u64,
        limit: usize,
        level: usize,
        show: bool,
        uniform: bool,
        mut item: impl FnMut(&mut Self, u64, usize, bool) -> Option<()>,
    ) -> Option<()> {
        let open = show && level > 0;
        if show && !open && count > 0 {
            self.text.push(ELLIPSIS);
        }
        for index in 0..count {
            let shown = open && index < limit as u64;
            if shown && index > 0 {
                self.text.push_str(", ");
            } else if open && index == limit as u64 {
                self.text.push_str(", ");
                self.text.push(ELLIPSIS);
            }
            let before = self.data.len();
            item(self, index, level.saturating_sub(1), shown)?;
            // An item of no bytes has a type of no bytes, so when all items
            // have that type the hidden rest need not be read, however many
            // the count claims. The items of a tuple or a struct each have
            // their own type, and their count is that of the type.
            if uniform && !shown && self.data.len() == before {
                break;
            }
        }
        self.push(show, close);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde::Serialize;

    use super::*;
    use crate::Typed;

    fn text<T: Serialize + Typed>(value: &T) -> Option<String> {
        let data = postcard::to_stdvec(value).unwrap();
        argument_text(&T::get_type(), &data)
    }

    fn shown<T: Serialize + Typed>(value: &T) -> String {
        text(value).unwrap()
    }

    #[derive(Serialize)]
    struct Point {
        x: i32,
        label: String,
    }

    unsafe impl Typed for Point {
        fn get_type() -> ObjectType {
            ObjectType::Struct(
                "Point".into(),
                vec![
                    ("x".into(), ObjectType::I32),
                    ("label".into(), ObjectType::String),
                ],
            )
        }
    }

    #[derive(Clone, Serialize)]
    struct Marker {}

    unsafe impl Typed for Marker {
        fn get_type() -> ObjectType {
            ObjectType::Struct("Marker".into(), vec![])
        }
    }

    #[derive(Clone, Serialize)]
    struct Item {
        marker: Marker,
        value: u8,
    }

    unsafe impl Typed for Item {
        fn get_type() -> ObjectType {
            ObjectType::Struct(
                "Item".into(),
                vec![
                    ("marker".into(), Marker::get_type()),
                    ("value".into(), ObjectType::U8),
                ],
            )
        }
    }

    #[derive(Serialize)]
    enum Mode {
        #[allow(dead_code)]
        Off,
        Fast,
    }

    unsafe impl Typed for Mode {
        fn get_type() -> ObjectType {
            ObjectType::Enum("Mode".into(), vec![("Off".into(), 0), ("Fast".into(), 5)])
        }
    }

    #[derive(Serialize)]
    enum Command {
        Stop,
        MoveTo { x: f32, y: f32 },
        SetGain(f64),
        Pair(u8, bool),
    }

    unsafe impl Typed for Command {
        fn get_type() -> ObjectType {
            ObjectType::DataEnum(
                "Command".into(),
                vec![
                    ("Stop".into(), VariantFields::Unit),
                    (
                        "MoveTo".into(),
                        VariantFields::Named(vec![
                            ("x".into(), ObjectType::F32),
                            ("y".into(), ObjectType::F32),
                        ]),
                    ),
                    (
                        "SetGain".into(),
                        VariantFields::Tuple(vec![ObjectType::F64]),
                    ),
                    (
                        "Pair".into(),
                        VariantFields::Tuple(vec![ObjectType::U8, ObjectType::Bool]),
                    ),
                ],
            )
        }
    }

    #[test]
    fn scalars_read_like_debug() {
        assert_eq!(shown(&200_u8), "200");
        assert_eq!(shown(&60_000_u16), "60000");
        assert_eq!(shown(&u32::MAX), "4294967295");
        assert_eq!(shown(&u64::MAX), "18446744073709551615");
        assert_eq!(shown(&-5_i8), "-5");
        assert_eq!(shown(&-300_i16), "-300");
        assert_eq!(shown(&i32::MIN), "-2147483648");
        assert_eq!(shown(&i64::MIN), "-9223372036854775808");
        assert_eq!(shown(&1.0_f32), "1.0");
        assert_eq!(shown(&0.1_f64), "0.1");
        assert_eq!(shown(&f64::NAN), "NaN");
        assert_eq!(shown(&true), "true");
        assert_eq!(shown(&()), "()");
        assert_eq!(shown(&String::from("a \"b\"\n")), r#""a \"b\"\n""#);
    }

    #[test]
    fn structs_and_enums_are_shown_by_name() {
        let point = Point {
            x: 3,
            label: "here".into(),
        };
        assert_eq!(shown(&point), r#"Point { x: 3, label: "here" }"#);
        assert_eq!(shown(&Marker {}), "Marker");
        // By position, not by discriminant.
        assert_eq!(shown(&Mode::Fast), "Fast");
        assert_eq!(shown(&Command::Stop), "Stop");
        assert_eq!(
            shown(&Command::MoveTo { x: 1.5, y: -2.0 }),
            "MoveTo { x: 1.5, y: -2.0 }"
        );
        assert_eq!(shown(&Command::SetGain(0.5)), "SetGain(0.5)");
        assert_eq!(shown(&Command::Pair(1, false)), "Pair(1, false)");
    }

    #[test]
    fn collections_read_like_debug() {
        assert_eq!(shown(&(3_u8, -2_i32)), "(3, -2)");
        assert_eq!(shown(&(7_u8,)), "(7,)");
        assert_eq!(shown(&[1_u16, 2, 3]), "[1, 2, 3]");
        assert_eq!(shown(&vec![true, false]), "[true, false]");
        assert_eq!(shown(&Vec::<u8>::new()), "[]");
        assert_eq!(shown(&Some(4_u32)), "Some(4)");
        assert_eq!(shown(&None::<u32>), "None");
        let map: HashMap<String, u8> = [("a".to_string(), 1)].into();
        assert_eq!(shown(&map), r#"{"a": 1}"#);
        assert_eq!(shown(&HashMap::<u8, u8>::new()), "{}");
        assert_eq!(shown(&vec![(), ()]), "[(), ()]");
    }

    #[test]
    fn long_strings_and_collections_are_shortened() {
        let long = "x".repeat(41);
        assert_eq!(shown(&long), format!("\"{}…\"", "x".repeat(40)));
        assert_eq!(shown(&"x".repeat(40)), format!("\"{}\"", "x".repeat(40)));
        // Cut by characters, not bytes.
        assert_eq!(shown(&"é".repeat(45)), format!("\"{}…\"", "é".repeat(40)));

        assert_eq!(shown(&(1..=6).collect::<Vec<u8>>()), "[1, 2, 3, 4, 5, 6]");
        assert_eq!(
            shown(&(1..=9).collect::<Vec<u8>>()),
            "[1, 2, 3, 4, 5, 6, …]"
        );
        assert_eq!(shown(&[0_u8; 7]), "[0, 0, 0, 0, 0, 0, …]");
        assert_eq!(shown(&(1, 2, 3, 4, 5, 6, 7)), "(1, 2, 3, 4, 5, 6, …)");

        let map: HashMap<u8, u8> = (0..10).map(|key| (key, key)).collect();
        let text = shown(&map);
        assert!(text.ends_with(", …}"), "{text}");
        assert_eq!(text.matches(": ").count(), 4, "{text}");
    }

    #[test]
    fn contents_deeper_than_two_levels_are_left_out() {
        assert_eq!(shown(&vec![vec![1_u8]]), "[[1]]");
        assert_eq!(shown(&vec![vec![vec![1_u8]]]), "[[[…]]]");
        assert_eq!(shown(&vec![vec![Vec::<u8>::new()]]), "[[[]]]");
        assert_eq!(
            shown(&vec![(1_u8, Some(Command::MoveTo { x: 1.0, y: 2.0 }))]),
            "[(1, Some(MoveTo { … }))]"
        );
        assert_eq!(shown(&Some(Some(vec![1_u8]))), "Some(Some([1]))");
        // A hidden item is still read, so the values after it are right.
        assert_eq!(shown(&(vec![vec![vec![1_u8, 2]]], 9_u8)), "([[…]], 9)");
    }

    #[test]
    fn the_whole_text_is_cut_to_a_hundred_characters() {
        let points: Vec<Point> = (0..6)
            .map(|x| Point {
                x,
                label: "a label of some length".into(),
            })
            .collect();
        let text = shown(&points);
        assert_eq!(text.chars().count(), MAX_TEXT, "{text}");
        assert!(
            text.starts_with("[Point { x: 0, label: \"a label"),
            "{text}"
        );
        assert!(text.ends_with('…'), "{text}");
    }

    #[test]
    fn malformed_bytes_have_no_text() {
        let point = postcard::to_stdvec(&Point {
            x: 3,
            label: "here".into(),
        })
        .unwrap();
        // Truncated.
        assert_eq!(
            argument_text(&Point::get_type(), &point[..point.len() - 1]),
            None
        );
        assert_eq!(argument_text(&ObjectType::U32, &[]), None);
        // Left over.
        assert_eq!(argument_text(&ObjectType::U8, &[1, 2]), None);
        // An unknown variant, Option tag or Boolean.
        assert_eq!(argument_text(&Mode::get_type(), &[2]), None);
        assert_eq!(argument_text(&Command::get_type(), &[9]), None);
        assert_eq!(
            argument_text(&ObjectType::Option(Box::new(ObjectType::U8)), &[2, 1]),
            None
        );
        assert_eq!(argument_text(&ObjectType::Bool, &[2]), None);
        // Not UTF-8.
        assert_eq!(argument_text(&ObjectType::String, &[2, 0xff, 0xfe]), None);
        // A count beyond the data.
        let vec_u8 = ObjectType::Vec(Box::new(ObjectType::U8));
        assert_eq!(argument_text(&vec_u8, &[200, 1, 1, 1, 1, 1, 1, 1]), None);
        // A type that does not match.
        assert_eq!(argument_text(&ObjectType::String, &point), None);
    }

    /// Items of no bytes take no time, whatever count the bytes claim.
    #[test]
    fn a_huge_count_of_empty_items_ends() {
        let mut data = Vec::new();
        data.extend(postcard::to_stdvec(&u64::MAX).unwrap());
        let units = ObjectType::Vec(Box::new(ObjectType::Empty));
        assert_eq!(
            argument_text(&units, &data).as_deref(),
            Some("[(), (), (), (), (), (), …]")
        );
        let nested = ObjectType::Vec(Box::new(ObjectType::Vec(Box::new(units))));
        let mut data = postcard::to_stdvec(&1_u8).unwrap();
        data.extend(postcard::to_stdvec(&1_u8).unwrap());
        data.extend(postcard::to_stdvec(&u64::MAX).unwrap());
        assert_eq!(argument_text(&nested, &data).as_deref(), Some("[[[…]]]"));
    }

    /// The fields of a tuple, a struct or a variant each have their own type,
    /// so a hidden one of no bytes does not end the reading of the others.
    #[test]
    fn hidden_fields_after_one_of_no_bytes_are_read() {
        assert_eq!(
            shown(&(vec![((), 9_u8)], vec![11_u8; 8])),
            "([(…)], [11, 11, 11, 11, 11, 11, …])"
        );
        let item = Item {
            marker: Marker {},
            value: 1,
        };
        assert_eq!(
            shown(&vec![item.clone(); 7]),
            "[Item { marker: Marker, value: 1 }, Item { marker: Marker, value: 1 }, \
             Item { marker: Marker, value…"
        );
        assert_eq!(shown(&(vec![vec![item]], Vec::<u8>::new())), "([[…]], [])");
        assert_eq!(
            shown(&(1, 2, 3, 4, 5, 6, Marker {}, 7)),
            "(1, 2, 3, 4, 5, 6, …)"
        );

        let variant = ObjectType::DataEnum(
            "Tagged".into(),
            vec![(
                "Value".into(),
                VariantFields::Tuple(vec![ObjectType::Empty, ObjectType::U8]),
            )],
        );
        let nested = ObjectType::Vec(Box::new(ObjectType::Vec(Box::new(variant))));
        // One vector of one vector of `Value((), 5)`.
        assert_eq!(
            argument_text(&nested, &[1, 1, 0, 5]).as_deref(),
            Some("[[Value(…)]]")
        );
    }
}
