//! Edits to the `settings.json` of a tool that shares it with the user.
//!
//! Gemini CLI accepts comments in this file and keeps them when it saves a
//! setting itself, so hcom reads the same syntax and changes only its own
//! entries. A file that doesn't parse is an error, never an empty object:
//! saving that would erase the user's settings.

use std::path::{Path, PathBuf};

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstArray, CstInputValue, CstNode, CstObject, CstRootNode};
use serde_json::{Map, Value};

#[derive(Debug, thiserror::Error)]
pub enum SettingsFileError {
    #[error("{} could not be read: {source}", path.display())]
    ReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{} is not valid JSON, fix it and try again: {source}", path.display())]
    ParseFailed {
        path: PathBuf,
        #[source]
        source: jsonc_parser::errors::ParseError,
    },
    #[error("{} must be a JSON object", path.display())]
    RootNotObject { path: PathBuf },
    #[error("`{key}` in {} must be {expected}", path.display())]
    WrongType {
        path: PathBuf,
        key: &'static str,
        expected: &'static str,
    },
    #[error("atomic write to {} failed: {source}", path.display())]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// A settings file as text plus its parsed root. Change `root`, then `save`.
#[derive(Debug)]
pub struct SettingsFile {
    path: PathBuf,
    text: String,
    pub root: Map<String, Value>,
}

impl SettingsFile {
    /// Load `path`. A missing or blank file is an empty object.
    pub fn load(path: &Path) -> Result<Self, SettingsFileError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(SettingsFileError::ReadFailed {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let cst = parse(&text).map_err(|source| SettingsFileError::ParseFailed {
            path: path.to_path_buf(),
            source,
        })?;
        let root = match cst.value() {
            None => Map::new(),
            Some(value) => match value.to_serde_value() {
                Some(Value::Object(root)) => root,
                _ => {
                    return Err(SettingsFileError::RootNotObject {
                        path: path.to_path_buf(),
                    });
                }
            },
        };
        Ok(Self {
            path: path.to_path_buf(),
            text,
            root,
        })
    }

    /// Write `root` back, leaving the text of unchanged entries as it was.
    pub fn save(&self) -> Result<(), SettingsFileError> {
        let cst = parse(&self.text).map_err(|source| SettingsFileError::ParseFailed {
            path: self.path.clone(),
            source,
        })?;
        sync_object(&cst.object_value_or_set(), &self.root);
        crate::paths::atomic_write_io(&self.path, &cst.to_string()).map_err(|source| {
            SettingsFileError::WriteFailed {
                path: self.path.clone(),
                source,
            }
        })
    }
}

/// JSON plus comments, the syntax Gemini CLI reads. It rejects trailing commas.
fn parse(text: &str) -> Result<CstRootNode, jsonc_parser::errors::ParseError> {
    CstRootNode::parse(
        text,
        &ParseOptions {
            allow_comments: true,
            allow_loose_object_property_names: false,
            allow_trailing_commas: false,
            allow_missing_commas: false,
            allow_single_quoted_strings: false,
            allow_hexadecimal_numbers: false,
            allow_unary_plus_numbers: false,
            allow_bare_decimal_point_numbers: false,
            allow_non_finite_numbers: false,
            allow_extended_string_escapes: false,
        },
    )
}

fn sync_object(object: &CstObject, wanted: &Map<String, Value>) {
    let mut present = std::collections::HashSet::new();
    // Backwards, because JSON parsers keep the last of a duplicated key.
    for prop in object.properties().into_iter().rev() {
        let name = prop.decoded_name().unwrap_or_default();
        let Some(value) = wanted.get(&name) else {
            prop.remove();
            continue;
        };
        if !present.insert(name) {
            continue;
        }
        let node = prop.value();
        if node.as_ref().and_then(CstNode::to_serde_value).as_ref() == Some(value) {
            continue;
        }
        match (prop.object_value(), prop.array_value(), value) {
            (Some(object), _, Value::Object(wanted)) => sync_object(&object, wanted),
            (_, Some(array), Value::Array(wanted)) => sync_array(&array, wanted),
            _ => prop.set_value(input_value(value)),
        }
    }
    for (name, value) in wanted {
        if !present.contains(name) {
            object.append(name, input_value(value));
        }
    }
}

/// Keep the elements that are still wanted, in order, and add the rest after
/// them.
fn sync_array(array: &CstArray, wanted: &[Value]) {
    let mut wanted = wanted.iter().peekable();
    let mut stale = Vec::new();
    let mut end = 0;
    for (index, element) in array.elements().into_iter().enumerate() {
        let value = element.to_serde_value();
        if wanted
            .next_if(|wanted| value.as_ref() == Some(*wanted))
            .is_some()
        {
            end = index + 1;
        } else {
            stale.push(element);
        }
    }
    for value in wanted {
        array.insert(end, input_value(value));
        end += 1;
    }
    for element in stale {
        element.remove();
    }
}

fn input_value(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(value) => CstInputValue::Bool(*value),
        Value::Number(value) => CstInputValue::Number(value.to_string()),
        Value::String(value) => CstInputValue::String(value.clone()),
        Value::Array(values) => CstInputValue::Array(values.iter().map(input_value).collect()),
        Value::Object(values) => CstInputValue::Object(
            values
                .iter()
                .map(|(name, value)| (name.clone(), input_value(value)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Save `text` after `edit`, and return what the file holds then.
    fn edited(text: &str, edit: impl FnOnce(&mut Map<String, Value>)) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, text).unwrap();
        let mut file = SettingsFile::load(&path).unwrap();
        edit(&mut file.root);
        file.save().unwrap();
        assert_eq!(SettingsFile::load(&path).unwrap().root, file.root);
        std::fs::read_to_string(&path).unwrap()
    }

    #[test]
    fn save_changes_only_the_edited_entries() {
        let text = r#"{
    // work account
    "z": 1.50, /* kept */
    "list": [
        // mine
        "a", "old"
    ],
    "gone": true,
    "a": { "b": [1,2] } // last
}
"#;
        assert_eq!(edited(text, |_| {}), text);
        assert_eq!(
            edited(text, |root| {
                root.remove("gone");
                root["list"] = json!(["a", "new"]);
                root["a"]["c"] = json!(null);
            }),
            r#"{
    // work account
    "z": 1.50, /* kept */
    "list": [
        // mine
        "a",
        "new"
    ],
    "a": {
        "b": [1,2],
        "c": null
    } // last
}
"#
        );
    }

    #[test]
    fn save_edits_the_last_of_a_duplicated_key() {
        assert_eq!(
            edited(r#"{"a": 1, "a": 2}"#, |root| root["a"] = json!(3)),
            r#"{"a": 1, "a": 3}"#
        );
    }

    #[test]
    fn missing_and_blank_files_load_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert!(SettingsFile::load(&path).unwrap().root.is_empty());
        for text in ["", " \n", "// nothing yet\n"] {
            std::fs::write(&path, text).unwrap();
            assert!(SettingsFile::load(&path).unwrap().root.is_empty());
        }
        let text = edited("// nothing yet\n", |root| {
            root.insert("a".into(), json!(1));
        });
        assert!(text.starts_with("// nothing yet\n"), "{text}");
    }
}
