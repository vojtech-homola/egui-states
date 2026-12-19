use std::collections::VecDeque;
use std::fmt::Write;
use std::path::Path;

use crate::InitValue;
use crate::State;
use crate::build_scripts::scripts;
use crate::build_scripts::states_creator_build::StateType;
use crate::protocol::data::DataType;
use crate::typed::{ObjectType, VariantFields};

fn data_type_to_rust_type(data_type: &DataType) -> &'static str {
    match data_type {
        DataType::U8 => "u8",
        DataType::U16 => "u16",
        DataType::U32 => "u32",
        DataType::U64 => "u64",
        DataType::I8 => "i8",
        DataType::I16 => "i16",
        DataType::I32 => "i32",
        DataType::I64 => "i64",
        DataType::F32 => "f32",
        DataType::F64 => "f64",
    }
}

#[derive(Clone, Copy)]
enum RustTypeContext {
    States,
    Structs,
    Enums,
}

/// Spells `object_type` in a generated module. The standard types are named
/// by their full paths, so that a generated enum or struct called `Option` or
/// `String`, which shadows the prelude in its module, does not replace them.
fn type_to_rust_type(object_type: &ObjectType, context: RustTypeContext) -> String {
    match object_type {
        ObjectType::U8 => "u8".to_string(),
        ObjectType::U16 => "u16".to_string(),
        ObjectType::U32 => "u32".to_string(),
        ObjectType::U64 => "u64".to_string(),
        ObjectType::I8 => "i8".to_string(),
        ObjectType::I16 => "i16".to_string(),
        ObjectType::I32 => "i32".to_string(),
        ObjectType::I64 => "i64".to_string(),
        ObjectType::F32 => "f32".to_string(),
        ObjectType::F64 => "f64".to_string(),
        ObjectType::Bool => "bool".to_string(),
        ObjectType::String => "::std::string::String".to_string(),
        ObjectType::Empty => "()".to_string(),
        ObjectType::Enum(name, _) | ObjectType::DataEnum(name, _) => match context {
            RustTypeContext::States => format!("enums::{name}"),
            RustTypeContext::Structs => format!("super::enums::{name}"),
            RustTypeContext::Enums => name.clone(),
        },
        ObjectType::Struct(name, _) => match context {
            RustTypeContext::States => format!("structs::{name}"),
            RustTypeContext::Structs => name.clone(),
            RustTypeContext::Enums => format!("super::structs::{name}"),
        },
        ObjectType::Tuple(elements) => match elements.len() {
            0 => "()".to_string(),
            1 => format!("({},)", type_to_rust_type(&elements[0], context)),
            _ => {
                let elements = elements
                    .iter()
                    .map(|element| type_to_rust_type(element, context))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({elements})")
            }
        },
        ObjectType::List(size, element) => {
            format!("[{}; {size}]", type_to_rust_type(element, context))
        }
        ObjectType::Vec(element) => {
            format!("::std::vec::Vec<{}>", type_to_rust_type(element, context))
        }
        ObjectType::Map(key, value) => format!(
            "::std::collections::HashMap<{}, {}>",
            type_to_rust_type(key, context),
            type_to_rust_type(value, context)
        ),
        ObjectType::Option(element) => {
            format!(
                "::std::option::Option<{}>",
                type_to_rust_type(element, context)
            )
        }
    }
}

fn float_value(value: f64, suffix: &str) -> String {
    if value.is_nan() {
        format!("{suffix}::NAN")
    } else if value == f64::INFINITY {
        format!("{suffix}::INFINITY")
    } else if value == f64::NEG_INFINITY {
        format!("{suffix}::NEG_INFINITY")
    } else {
        format!("{value:?}{suffix}")
    }
}

fn init_to_rust_value(init: &InitValue, object_type: &ObjectType) -> String {
    match (init, object_type) {
        (InitValue::U8(value), ObjectType::U8) => format!("{value}u8"),
        (InitValue::U16(value), ObjectType::U16) => format!("{value}u16"),
        (InitValue::U32(value), ObjectType::U32) => format!("{value}u32"),
        (InitValue::U64(value), ObjectType::U64) => format!("{value}u64"),
        (InitValue::I8(value), ObjectType::I8) => format!("{value}i8"),
        (InitValue::I16(value), ObjectType::I16) => format!("{value}i16"),
        (InitValue::I32(value), ObjectType::I32) => format!("{value}i32"),
        (InitValue::I64(value), ObjectType::I64) => format!("{value}i64"),
        (InitValue::F32(value), ObjectType::F32) => float_value(*value as f64, "f32"),
        (InitValue::F64(value), ObjectType::F64) => float_value(*value, "f64"),
        (InitValue::Bool(value), ObjectType::Bool) => value.to_string(),
        (InitValue::String(value), ObjectType::String) => {
            format!("::std::string::String::from({value:?})")
        }
        (InitValue::Enum(variant), ObjectType::Enum(name, _)) => {
            format!("enums::{name}::{variant}")
        }
        (InitValue::DataEnum(variant, values), ObjectType::DataEnum(name, variants)) => {
            let fields = variants
                .iter()
                .find(|(known, _)| known == variant)
                .map(|(_, fields)| fields)
                .expect("Mismatched InitValue and ObjectType");
            match fields {
                VariantFields::Unit => format!("enums::{name}::{variant}"),
                VariantFields::Named(fields) => {
                    let values = values
                        .iter()
                        .zip(fields.iter())
                        .map(|(value, (field, typ))| {
                            format!("{field}: {}", init_to_rust_value(value, typ))
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("enums::{name}::{variant} {{ {values} }}")
                }
                VariantFields::Tuple(types) => {
                    let values = values
                        .iter()
                        .zip(types.iter())
                        .map(|(value, typ)| init_to_rust_value(value, typ))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("enums::{name}::{variant}({values})")
                }
            }
        }
        (InitValue::Option(None), ObjectType::Option(element)) => format!(
            "::std::option::Option::<{}>::None",
            type_to_rust_type(element, RustTypeContext::States)
        ),
        (InitValue::Option(Some(value)), ObjectType::Option(element)) => {
            format!(
                "::std::option::Option::Some({})",
                init_to_rust_value(value, element)
            )
        }
        (InitValue::Tuple(values), ObjectType::Tuple(types)) => match values.len() {
            0 => "()".to_string(),
            1 => format!("({},)", init_to_rust_value(&values[0], &types[0])),
            _ => {
                let values = values
                    .iter()
                    .zip(types.iter())
                    .map(|(value, typ)| init_to_rust_value(value, typ))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({values})")
            }
        },
        (InitValue::List(values), ObjectType::List(_, element)) => {
            let values = values
                .iter()
                .map(|value| init_to_rust_value(value, element))
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{values}]")
        }
        (InitValue::Vec(values), ObjectType::Vec(element)) => {
            if values.is_empty() {
                format!(
                    "::std::vec::Vec::<{}>::new()",
                    type_to_rust_type(element, RustTypeContext::States)
                )
            } else {
                let values = values
                    .iter()
                    .map(|value| init_to_rust_value(value, element))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("::std::vec![{values}]")
            }
        }
        (InitValue::Map(values), ObjectType::Map(key_type, value_type)) => {
            // Entry order is already canonical, see `InitialValue for HashMap`.
            let values = values
                .iter()
                .map(|(key, value)| {
                    format!(
                        "({}, {})",
                        init_to_rust_value(key, key_type),
                        init_to_rust_value(value, value_type)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "::std::collections::HashMap::<{}, {}>::from([{values}])",
                type_to_rust_type(key_type, RustTypeContext::States),
                type_to_rust_type(value_type, RustTypeContext::States)
            )
        }
        (InitValue::Struct(name, values), ObjectType::Struct(_, fields)) => {
            let values = values
                .iter()
                .zip(fields.iter())
                .map(|((field, value), (_, typ))| {
                    format!("{field}: {}", init_to_rust_value(value, typ))
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("structs::{name} {{ {values} }}")
        }
        _ => panic!("Mismatched InitValue and ObjectType"),
    }
}

fn state_field_type(state: &StateType) -> String {
    match state {
        StateType::Value(_, typ, _, _) => format!(
            "s::Value<{}>",
            type_to_rust_type(typ, RustTypeContext::States)
        ),
        StateType::ValueTake(_, typ) => format!(
            "s::ValueTake<{}>",
            type_to_rust_type(typ, RustTypeContext::States)
        ),
        StateType::Static(_, typ, _) => format!(
            "s::Static<{}>",
            type_to_rust_type(typ, RustTypeContext::States)
        ),
        StateType::Signal(_, typ, _) => format!(
            "s::Signal<{}>",
            type_to_rust_type(typ, RustTypeContext::States)
        ),
        StateType::Request(_, request, answer) => format!(
            "s::Request<{}, {}>",
            type_to_rust_type(request, RustTypeContext::States),
            type_to_rust_type(answer, RustTypeContext::States)
        ),
        StateType::Query(_, question, answer, _) => format!(
            "s::Query<{}, {}>",
            type_to_rust_type(question, RustTypeContext::States),
            type_to_rust_type(answer, RustTypeContext::States)
        ),
        StateType::ValueVec(_, typ) => format!(
            "s::VecState<{}>",
            type_to_rust_type(typ, RustTypeContext::States)
        ),
        StateType::ValueMap(_, key, value) => format!(
            "s::MapState<{}, {}>",
            type_to_rust_type(key, RustTypeContext::States),
            type_to_rust_type(value, RustTypeContext::States)
        ),
        StateType::Data(_, typ, header, _) => {
            format!("s::Data<{}>", data_parameters(typ, header))
        }
        StateType::DataTake(_, typ, header, _) => {
            format!("s::DataTake<{}>", data_parameters(typ, header))
        }
        StateType::DataMulti(_, typ, header, _) => {
            format!("s::DataMulti<{}>", data_parameters(typ, header))
        }
        StateType::DataMultiTake(_, typ, header, _) => {
            format!("s::DataMultiTake<{}>", data_parameters(typ, header))
        }
        StateType::Download(_, meta) => format!("s::Download{}", meta_parameter(meta)),
        StateType::Upload(_, meta) => format!("s::Upload{}", meta_parameter(meta)),
        StateType::Image(_, header, _) => format!("s::Image{}", meta_parameter(header)),
        StateType::ImageMulti(_, header, _) => {
            format!("s::ImageMulti{}", meta_parameter(header))
        }
        StateType::SubState(_, state_class, ..) => state_class.to_string(),
    }
}

/// The type parameter of a transfer endpoint or image: empty without
/// metadata or a header.
fn meta_parameter(meta: &Option<ObjectType>) -> String {
    match meta {
        None => String::new(),
        Some(meta) => format!("<{}>", type_to_rust_type(meta, RustTypeContext::States)),
    }
}

/// The type parameters of a Data state: its element type and, when it has
/// one, its header type.
fn data_parameters(data_type: &DataType, header: &Option<ObjectType>) -> String {
    let element = data_type_to_rust_type(data_type);
    match header {
        None => element.to_string(),
        Some(header) => format!(
            "{element}, {}",
            type_to_rust_type(header, RustTypeContext::States)
        ),
    }
}

/// The turbofish of an image constructor: none without a header, whose type
/// the field infers.
fn image_turbofish(header: &Option<ObjectType>) -> String {
    match header {
        None => String::new(),
        Some(header) => format!("<{}>::", type_to_rust_type(header, RustTypeContext::States)),
    }
}

/// The turbofish of a transfer endpoint's constructor: `<()>::` without
/// metadata.
fn turbofish(meta: &Option<ObjectType>) -> String {
    match meta {
        None => "<()>::".to_string(),
        Some(meta) => format!("<{}>::", type_to_rust_type(meta, RustTypeContext::States)),
    }
}

fn state_field_doc(state: &StateType) -> &'static str {
    match state {
        StateType::Value(..) => "Bidirectional synchronized value.",
        StateType::ValueTake(..) => "One-shot value consumed by the client.",
        StateType::Static(..) => "Server-controlled value mirrored to the client.",
        StateType::Image(..) => "Server-controlled image mirrored to the client.",
        StateType::ImageMulti(..) => "Server-controlled keyed images mirrored to the client.",
        StateType::ValueMap(..) => "Server-controlled map mirrored to the client.",
        StateType::ValueVec(..) => "Server-controlled vector mirrored to the client.",
        StateType::Signal(..) => "Client-to-server event.",
        StateType::Request(..) => "Client-to-server request answered by one handler.",
        StateType::Query(..) => "Server-to-client question answered by the client UI.",
        StateType::Data(..) => "Server-controlled numeric buffer.",
        StateType::DataTake(..) => "One-shot numeric buffer consumed by the client.",
        StateType::DataMulti(..) => "Server-controlled keyed numeric buffers.",
        StateType::DataMultiTake(..) => "Keyed one-shot numeric buffers consumed by the client.",
        StateType::Download(..) => "Endpoint that sends files to the client.",
        StateType::Upload(..) => "Endpoint that receives files from the client.",
        StateType::SubState(..) => "Nested group of synchronized states.",
    }
}

/// The expression of a field's send priority: `true` when it is marked,
/// otherwise the `low_priority` argument of the enclosing group (`inherits`),
/// or `false` in the root.
fn priority(low: bool, inherits: bool) -> &'static str {
    match (low, inherits) {
        (true, _) => "true",
        (false, true) => "low_priority",
        (false, false) => "false",
    }
}

/// The expression that creates `state`; `inherits` in a nested group, whose
/// bulk states take the group's `low_priority` argument unless marked.
fn state_initializer(state: &StateType, inherits: bool) -> String {
    match state {
        StateType::Value(name, typ, init, queue) => format!(
            "s::Value::new(server, format!(\"{{parent}}.{}\"), {}, {})?",
            name,
            init_to_rust_value(init, typ),
            queue
        ),
        StateType::ValueTake(name, typ) => format!(
            "s::ValueTake::<{}>::new(server, format!(\"{{parent}}.{}\"))?",
            type_to_rust_type(typ, RustTypeContext::States),
            name
        ),
        StateType::Static(name, typ, init) => format!(
            "s::Static::new(server, format!(\"{{parent}}.{}\"), {})?",
            name,
            init_to_rust_value(init, typ)
        ),
        StateType::Signal(name, typ, queue) => format!(
            "s::Signal::<{}>::new(server, format!(\"{{parent}}.{}\"), {})?",
            type_to_rust_type(typ, RustTypeContext::States),
            name,
            queue
        ),
        StateType::Request(name, request, answer) => format!(
            "s::Request::<{}, {}>::new(server, format!(\"{{parent}}.{}\"))?",
            type_to_rust_type(request, RustTypeContext::States),
            type_to_rust_type(answer, RustTypeContext::States),
            name
        ),
        StateType::Query(name, question, answer, capacity) => format!(
            "s::Query::<{}, {}>::new(server, format!(\"{{parent}}.{}\"), {})?",
            type_to_rust_type(question, RustTypeContext::States),
            type_to_rust_type(answer, RustTypeContext::States),
            name,
            capacity
        ),
        StateType::ValueVec(name, typ) => format!(
            "s::VecState::<{}>::new(server, format!(\"{{parent}}.{}\"))?",
            type_to_rust_type(typ, RustTypeContext::States),
            name
        ),
        StateType::ValueMap(name, key, value) => format!(
            "s::MapState::<{}, {}>::new(server, format!(\"{{parent}}.{}\"))?",
            type_to_rust_type(key, RustTypeContext::States),
            type_to_rust_type(value, RustTypeContext::States),
            name
        ),
        StateType::Data(name, typ, header, low) => format!(
            "s::Data::<{}>::new(server, format!(\"{{parent}}.{}\"), {})?",
            data_parameters(typ, header),
            name,
            priority(*low, inherits)
        ),
        StateType::DataTake(name, typ, header, low) => format!(
            "s::DataTake::<{}>::new(server, format!(\"{{parent}}.{}\"), {})?",
            data_parameters(typ, header),
            name,
            priority(*low, inherits)
        ),
        StateType::DataMulti(name, typ, header, low) => format!(
            "s::DataMulti::<{}>::new(server, format!(\"{{parent}}.{}\"), {})?",
            data_parameters(typ, header),
            name,
            priority(*low, inherits)
        ),
        StateType::DataMultiTake(name, typ, header, low) => format!(
            "s::DataMultiTake::<{}>::new(server, format!(\"{{parent}}.{}\"), {})?",
            data_parameters(typ, header),
            name,
            priority(*low, inherits)
        ),
        StateType::Download(name, meta) => format!(
            "s::Download::{}new(server, format!(\"{{parent}}.{}\"))?",
            turbofish(meta),
            name
        ),
        StateType::Upload(name, meta) => format!(
            "s::Upload::{}new(server, format!(\"{{parent}}.{}\"))?",
            turbofish(meta),
            name
        ),
        StateType::Image(name, header, low) => format!(
            "s::Image::{}new(server, format!(\"{{parent}}.{}\"), {})?",
            image_turbofish(header),
            name,
            priority(*low, inherits)
        ),
        StateType::ImageMulti(name, header, low) => format!(
            "s::ImageMulti::{}new(server, format!(\"{{parent}}.{}\"), {})?",
            image_turbofish(header),
            name,
            priority(*low, inherits)
        ),
        // Only a group with bulk states takes the priority.
        StateType::SubState(name, state_class, _, low) => match state.takes_priority() {
            true => format!(
                "{state_class}::new(server, &format!(\"{{parent}}.{}\"), {})?",
                name,
                priority(*low, inherits)
            ),
            false => format!(
                "{state_class}::new(server, &format!(\"{{parent}}.{}\"))?",
                name
            ),
        },
    }
}

fn write_state(
    output: &mut String,
    state_class: &str,
    states: &[StateType],
    used_states: &mut Vec<String>,
) {
    for state in states {
        if let StateType::SubState(_, state_class, sub_states, _) = state {
            if used_states.iter().any(|used| used == state_class) {
                continue;
            }
            used_states.push(state_class.to_string());
            write_state(output, state_class, sub_states, used_states);
        }
    }

    writeln!(
        output,
        "\n/// Generated server handles for the `{state_class}` state group.\n#[derive(Clone)]\npub struct {state_class} {{"
    )
    .unwrap();
    for state in states {
        writeln!(
            output,
            "    /// {}\n    pub {}: {},",
            state_field_doc(state),
            state.name(),
            state_field_type(state)
        )
        .unwrap();
    }
    output.push_str("}\n");

    // A group with images or buffers takes the priority of the field it is
    // created for, so one type serves fields of either priority.
    let inherits = states.iter().any(StateType::takes_priority);
    let (doc, parameter) = match inherits {
        true => (
            " With `low_priority`, its images and\n    /// buffers use the low-priority lane.",
            ", low_priority: bool",
        ),
        false => ("", ""),
    };
    writeln!(
        output,
        "\nimpl {state_class} {{\n    /// Registers this state group below `parent`.{doc}\n    pub fn new(server: &s::StateServer, parent: &str{parameter}) -> s::Result<Self> {{\n        Ok(Self {{"
    )
    .unwrap();
    for state in states {
        let field = state.name();
        writeln!(
            output,
            "            {field}: {},",
            state_initializer(state, inherits)
        )
        .unwrap();
    }
    output.push_str("        })\n    }\n}\n");
}

fn order_structs(items: &[(String, ObjectType)], order: &mut VecDeque<String>) {
    for (_, item_type) in items {
        if let ObjectType::Struct(name, fields) = item_type
            && !order.contains(name)
        {
            order.push_front(name.clone());
            order_structs(fields, order);
        }
    }
}

const ENUM_DERIVES: &[&str] = &["Clone", "Copy", "Debug", "PartialEq", "Eq", "Hash"];
const STRUCT_DERIVES: &[&str] = &["Clone"];
const DATA_ENUM_DERIVES: &[&str] = &["Clone"];
const TYPED_DERIVES: &[&str] = &[
    "Serialize",
    "Deserialize",
    "Typed",
    "serde::Serialize",
    "serde::Deserialize",
    "egui_states::serde::Serialize",
    "egui_states::serde::Deserialize",
    "egui_states::Typed",
];

fn normalize_derive_path(path: &str) -> String {
    path.chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>()
        .trim_start_matches("::")
        .to_owned()
}

fn merged_derives(automatic: &[&str], requested: Option<&[String]>) -> String {
    let mut derives = automatic
        .iter()
        .map(|derive| (*derive).to_owned())
        .collect::<Vec<_>>();
    let mut normalized_derives = derives.clone();

    for requested in requested.into_iter().flatten() {
        let normalized = normalize_derive_path(requested);
        if automatic.contains(&normalized.as_str()) || TYPED_DERIVES.contains(&normalized.as_str())
        {
            continue;
        }
        if !normalized_derives.contains(&normalized) {
            derives.push(requested.clone());
            normalized_derives.push(normalized);
        }
    }

    derives.join(", ")
}

fn render_rust<S: State>() -> Result<(String, Option<String>, Option<String>), String> {
    let (states, version_hash, rust_derives) = scripts::parse_states::<S>();
    rust_derives.validate();
    scripts::validate_states(&states, scripts::Target::Rust);

    let mut values_list = Vec::new();
    scripts::states_into_values_list(&states, &mut values_list);
    let scripts::CustomTypes {
        enums,
        data_enums,
        structs,
    } = scripts::get_custom_types(&values_list, scripts::Target::Rust);

    let mut struct_order = VecDeque::new();
    for (struct_name, items) in &structs {
        if !struct_order.contains(struct_name) {
            struct_order.push_front(struct_name.clone());
            order_structs(items, &mut struct_order);
        }
    }

    let mut enums_output = String::from(
        "//! Custom enum types used by the generated state server.\n\n// Generated by build.rs, do not edit\n",
    );
    for (enum_name, variants) in &enums {
        let derives = merged_derives(ENUM_DERIVES, rust_derives.enum_derives(enum_name));
        writeln!(
            enums_output,
            "\n/// Generated protocol enum `{enum_name}`.\n#[egui_states::typed]\n#[derive({derives})]\npub enum {enum_name} {{"
        )
        .unwrap();
        for (variant, value) in variants {
            writeln!(
                enums_output,
                "    /// Protocol variant with discriminant `{value}`.\n    {variant} = {value},"
            )
            .unwrap();
        }
        enums_output.push_str("}\n");
    }
    for (enum_name, variants) in &data_enums {
        let derives = merged_derives(DATA_ENUM_DERIVES, rust_derives.enum_derives(enum_name));
        writeln!(
            enums_output,
            "\n/// Generated protocol enum `{enum_name}`.\n#[egui_states::typed]\n#[derive({derives})]\npub enum {enum_name} {{"
        )
        .unwrap();
        for (variant, fields) in variants {
            match fields {
                VariantFields::Unit => {
                    writeln!(
                        enums_output,
                        "    /// Protocol variant `{variant}`.\n    {variant},"
                    )
                    .unwrap();
                }
                VariantFields::Named(fields) => {
                    writeln!(
                        enums_output,
                        "    /// Protocol variant `{variant}`.\n    {variant} {{"
                    )
                    .unwrap();
                    for (field, typ) in fields {
                        writeln!(
                            enums_output,
                            "        /// Generated `{field}` field.\n        {field}: {},",
                            type_to_rust_type(typ, RustTypeContext::Enums)
                        )
                        .unwrap();
                    }
                    enums_output.push_str("    },\n");
                }
                VariantFields::Tuple(types) => {
                    let types = types
                        .iter()
                        .map(|typ| type_to_rust_type(typ, RustTypeContext::Enums))
                        .collect::<Vec<_>>()
                        .join(", ");
                    writeln!(
                        enums_output,
                        "    /// Protocol variant `{variant}`.\n    {variant}({types}),"
                    )
                    .unwrap();
                }
            }
        }
        enums_output.push_str("}\n");
    }

    let mut structs_output = String::from(
        "//! Custom struct types used by the generated state server.\n\n// Generated by build.rs, do not edit\n",
    );
    for struct_name in &struct_order {
        let fields = &structs[struct_name];
        let derives = merged_derives(STRUCT_DERIVES, rust_derives.struct_derives(struct_name));
        writeln!(
            structs_output,
            "\n/// Generated protocol struct `{struct_name}`.\n#[egui_states::typed]\n#[derive({derives})]\npub struct {struct_name} {{"
        )
        .unwrap();
        for (field, typ) in fields {
            writeln!(
                structs_output,
                "    /// Generated `{field}` field.\n    pub {field}: {},",
                type_to_rust_type(typ, RustTypeContext::Structs)
            )
            .unwrap();
        }
        structs_output.push_str("}\n");
    }

    let mut states_output = String::from(
        "//! Typed server bindings generated from the egui client state tree.\n\n// Generated by build.rs, do not edit\n",
    );
    // A module exists only when the state tree has such types.
    let has_enums = !enums.is_empty() || !data_enums.is_empty();
    let has_structs = !structs.is_empty();
    if has_enums {
        states_output.push_str("/// Custom enum types used by the state tree.\npub mod enums;\n");
    }
    if has_structs {
        states_output
            .push_str("/// Custom struct types used by the state tree.\npub mod structs;\n");
    }
    states_output.push_str("\nuse egui_states::server as s;\n");

    let StateType::SubState(_, root_name, substates, _) = &states else {
        return Err("Root state must be a SubState".to_string());
    };

    let mut used_states = Vec::new();
    for state in substates {
        if let StateType::SubState(_, state_class, sub_states, _) = state {
            if used_states.iter().any(|used| used == state_class) {
                continue;
            }
            used_states.push(state_class.to_string());
            write_state(
                &mut states_output,
                state_class,
                sub_states,
                &mut used_states,
            );
        }
    }

    writeln!(
        states_output,
        "\n/// Generated handles for the root `{root_name}` state group.\n#[derive(Clone)]\npub struct {root_name} {{"
    )
    .unwrap();
    for state in substates {
        writeln!(
            states_output,
            "    /// {}\n    pub {}: {},",
            state_field_doc(state),
            state.name(),
            state_field_type(state)
        )
        .unwrap();
    }
    states_output.push_str("}\n");

    writeln!(
        states_output,
        "\nimpl {root_name} {{\n    /// Registers the complete state tree with `server`.\n    pub fn new(server: &s::StateServer) -> s::Result<Self> {{\n        let parent = \"root\";\n        Ok(Self {{"
    )
    .unwrap();
    for state in substates {
        let field = state.name();
        writeln!(
            states_output,
            "            {field}: {},",
            state_initializer(state, false)
        )
        .unwrap();
    }
    states_output.push_str("        })\n    }\n}\n\n");

    writeln!(
        states_output,
        "/// Ready-to-use server with the generated state tree.\npub struct StatesServer {{\n    server: s::StateServer,\n    /// Typed handles for every synchronized state.\n    pub states: {root_name},\n}}\n"
    )
    .unwrap();
    // The prelude types and traits are named by their full paths, so that a
    // state group called `Option` or `Send` does not replace them. `Ok` and
    // the `Clone` derive stay bare: a struct with named fields takes neither
    // a value nor a macro name.
    writeln!(
        states_output,
        "impl StatesServer {{\n    /// Stable hash of the generated state layout.\n    pub const VERSION_HASH: u64 = {version_hash};\n\n    /// Creates a server with default options.\n    pub fn new() -> s::Result<Self> {{\n        Self::with_options(s::ServerOptions::new())\n    }}\n\n    /// Creates and finalizes a server with explicit options.\n    pub fn with_options(options: s::ServerOptions) -> s::Result<Self> {{\n        let server = s::StateServer::with_options(options)?;\n        let states = {root_name}::new(&server)?;\n        server.finalize()?;\n        Ok(Self {{ server, states }})\n    }}\n\n    /// Returns the underlying native server.\n    pub fn state_server(&self) -> &s::StateServer {{\n        &self.server\n    }}\n\n    /// Starts listening on `port` for clients.\n    ///\n    /// `ip_addr` selects the IPv4 interface; `None` binds only the loopback\n    /// address `127.0.0.1`. `token` optionally requires client authentication. A call\n    /// made while the server is running with the same settings succeeds\n    /// without effect; to change the address or token, call [`Self::stop`]\n    /// first. See [`s::StateServer::start`].\n    pub fn start(&self, port: u16, ip_addr: ::std::option::Option<::std::net::Ipv4Addr>, token: ::std::option::Option<::std::string::String>) -> s::Result<()> {{\n        self.server.start(port, ip_addr, token)\n    }}\n\n    /// Stops the server.\n    pub fn stop(&self) {{\n        self.server.stop();\n    }}\n\n    /// Requests an immediate or delayed client repaint.\n    pub fn update(&self, duration: ::std::option::Option<f32>) -> s::Result<()> {{\n        self.server.update(duration)\n    }}\n\n    /// Disconnects `client`, active or passive, or the active client with\n    /// `None`.\n    ///\n    /// See [`s::StateServer::disconnect_client`].\n    pub fn disconnect_client(&self, client: ::std::option::Option<&s::ClientInfo>) {{\n        self.server.disconnect_client(client);\n    }}\n\n    /// Returns the connected clients: the active one first, then the passive\n    /// ones.\n    ///\n    /// See [`s::StateServer::clients`].\n    pub fn clients(&self) -> ::std::vec::Vec<s::ClientInfo> {{\n        self.server.clients()\n    }}\n\n    /// Returns whether the server is listening.\n    pub fn is_running(&self) -> bool {{\n        self.server.is_running()\n    }}\n\n    /// Returns whether the active client is connected.\n    pub fn is_connected(&self) -> bool {{\n        self.server.is_connected()\n    }}\n\n    /// Returns the address the server listens on, or `None` when stopped.\n    pub fn address(&self) -> ::std::option::Option<::std::net::SocketAddrV4> {{\n        self.server.address()\n    }}\n\n    /// Returns the SHA-256 fingerprint of the TLS certificate, or `None` when\n    /// TLS is off. See [`s::StateServer::tls_fingerprint`].\n    pub fn tls_fingerprint(&self) -> ::std::option::Option<::std::string::String> {{\n        self.server.tls_fingerprint()\n    }}\n\n    /// Starts or reloads the root website. See [`s::StateServer::start_web`].\n    pub fn start_web(&self) -> s::Result<()> {{\n        self.server.start_web()\n    }}\n\n    /// Starts or reloads a website. See [`s::StateServer::start_web_at`].\n    pub fn start_web_at(&self, mount: &str, path: ::std::option::Option<&::std::path::Path>) -> s::Result<()> {{\n        self.server.start_web_at(mount, path)\n    }}\n\n    /// Starts a website with a byte limit. See [`s::StateServer::start_web_at_with_limit`].\n    pub fn start_web_at_with_limit(&self, mount: &str, path: ::std::option::Option<&::std::path::Path>, max_size: u64) -> s::Result<()> {{\n        self.server.start_web_at_with_limit(mount, path, max_size)\n    }}\n\n    /// Stops only the root website.\n    pub fn stop_web(&self) {{\n        self.server.stop_web();\n    }}\n\n    /// Stops one website. See [`s::StateServer::stop_web_at`].\n    pub fn stop_web_at(&self, mount: &str) -> s::Result<()> {{\n        self.server.stop_web_at(mount)\n    }}\n\n    /// Returns whether the root website is active.\n    pub fn is_web_running(&self) -> bool {{\n        self.server.is_web_running()\n    }}\n\n    /// Returns whether this exact mount is active.\n    pub fn is_web_running_at(&self, mount: &str) -> s::Result<bool> {{\n        self.server.is_web_running_at(mount)\n    }}\n\n    /// Returns the configured root directory, if any.\n    pub fn web_path(&self) -> ::std::option::Option<::std::path::PathBuf> {{\n        self.server.web_path()\n    }}\n\n    /// Returns the configured directory of this mount, if any.\n    pub fn web_path_at(&self, mount: &str) -> s::Result<::std::option::Option<::std::path::PathBuf>> {{\n        self.server.web_path_at(mount)\n    }}\n\n    /// Registers a callback for client connections, active and passive.\n    ///\n    /// The connect and disconnect callbacks of all clients run one at a\n    /// time, so a slow one delays the others, the active client's\n    /// disconnect included: keep them short and hand long work to another\n    /// thread. See [`s::StateServer::on_connect`].\n    #[track_caller]\n    pub fn on_connect<R: s::CallbackResult>(&self, callback: impl ::std::ops::Fn(s::ClientInfo) -> R + ::std::marker::Send + ::std::marker::Sync + 'static) -> s::CallbackHandle {{\n        self.server.on_connect(callback)\n    }}\n\n    /// Registers a callback for client disconnections, active and passive.\n    ///\n    /// It runs after the connect and disconnect callbacks queued before it,\n    /// one at a time, so a slow callback of any client delays it: keep them\n    /// short and hand long work to another thread. See\n    /// [`s::StateServer::on_disconnect`].\n    #[track_caller]\n    pub fn on_disconnect<R: s::CallbackResult>(&self, callback: impl ::std::ops::Fn(s::ClientInfo) -> R + ::std::marker::Send + ::std::marker::Sync + 'static) -> s::CallbackHandle {{\n        self.server.on_disconnect(callback)\n    }}\n\n    /// Registers the callback that decides whether a client may connect.\n    ///\n    /// See [`s::StateServer::on_connect_request`].\n    #[track_caller]\n    pub fn on_connect_request(&self, callback: impl ::std::ops::Fn(&s::ConnectRequest) -> bool + ::std::marker::Send + ::std::marker::Sync + 'static) -> s::CallbackHandle {{\n        self.server.on_connect_request(callback)\n    }}\n\n    /// Registers a callback for diagnostic client messages.\n    ///\n    /// See [`s::StateServer::on_client_message`].\n    #[track_caller]\n    pub fn on_client_message<R: s::CallbackResult>(&self, callback: impl ::std::ops::Fn(s::ClientInfo, ::std::string::String) -> R + ::std::marker::Send + ::std::marker::Sync + 'static) -> s::CallbackHandle {{\n        self.server.on_client_message(callback)\n    }}\n}}"
    )
    .unwrap();

    Ok((
        states_output,
        has_enums.then_some(enums_output),
        has_structs.then_some(structs_output),
    ))
}

/// Generates typed Rust server bindings as a module.
///
/// The output directory is created when necessary and receives `mod.rs`, plus
/// `enums.rs` when the state tree uses a `#[typed]` enum and `structs.rs` when
/// it uses a `#[typed]` struct. Files whose contents did not change are left
/// untouched so the generator does not trigger unnecessary recompilation, and
/// a generated `enums.rs` or `structs.rs` that is no longer needed is removed.
/// Declare the generated directory as a module in the server crate and enable
/// the `egui_states` `server` feature.
///
/// Generated files must not be edited by hand; rebuild them from the shared
/// Rust [`State`] definition instead.
///
/// # Errors
///
/// Returns an error if source rendering fails or the output directory/files
/// cannot be created or written.
///
/// # Panics
///
/// Panics, before it writes a file, if the state tree cannot be generated:
///
/// - a state group, struct or enum is defined inconsistently in different
///   locations, or conflicts with a generated symbol such as `StatesServer`,
///   `enums`, `structs`, or `s`;
/// - a state group, struct or enum is named with a raw identifier, which the
///   Python bindings of the same state tree could not use. A name that is
///   only a Python keyword, such as `None`, is accepted here and rejected by
///   [`generate_python`](super::generate_python);
/// - the unit type `()` is used anywhere but as the whole type of a `Signal`
///   or a `ValueTake`.
pub fn generate_rust<S: State>(directory: impl AsRef<Path>) -> Result<(), String> {
    let (states, enums, structs) = render_rust::<S>()?;
    scripts::write_generated_files(
        directory.as_ref(),
        [
            ("mod.rs", Some(states.as_str())),
            ("enums.rs", enums.as_deref()),
            ("structs.rs", structs.as_deref()),
        ],
    )
}
