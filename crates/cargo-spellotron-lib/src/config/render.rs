// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use toml_edit::{Array, InlineTable, Value};

/// A string rendered as a TOML basic string.
#[must_use]
pub(crate) fn string(value: &str) -> String {
    Value::from(value).to_string()
}

/// Strings rendered as a TOML array.
#[must_use]
pub(crate) fn strings<I, S>(values: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut array = Array::new();
    for value in values {
        array.push(value.as_ref());
    }

    Value::Array(array).to_string()
}

/// String pairs rendered as a TOML inline table.
#[must_use]
pub(crate) fn string_map<'a>(values: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut table = InlineTable::new();
    for (key, value) in values {
        let _previous = table.insert(key, value.into());
    }

    Value::InlineTable(table).to_string()
}

/// String-to-array pairs rendered as a TOML inline table.
#[must_use]
pub(crate) fn string_array_map<'a>(values: impl IntoIterator<Item = (&'a str, &'a [String])>) -> String {
    let mut table = InlineTable::new();
    for (key, values) in values {
        let value = if let [value] = values {
            value.as_str().into()
        } else {
            let mut array = Array::new();
            for value in values {
                array.push(value.as_str());
            }
            Value::Array(array)
        };
        let _previous = table.insert(key, value);
    }

    Value::InlineTable(table).to_string()
}

#[cfg(test)]
mod tests {
    use super::{string, string_array_map, string_map, strings};

    fn parses(rendered: &str) -> toml::Value {
        toml::from_str::<toml::Table>(&format!("value = {rendered}"))
            .expect("the rendered value is valid TOML")
            .remove("value")
            .expect("the value is present")
    }

    #[test]
    fn strings_escape_every_toml_sensitive_character() {
        let value = "quote \" slash \\ controls \u{0008}\u{001f}\nmultiline";

        assert_eq!(parses(&string(value)).as_str(), Some(value));
        assert_eq!(
            parses(&strings([value, "second"])).as_array().and_then(|values| values[0].as_str()),
            Some(value)
        );
    }

    #[test]
    fn inline_tables_escape_keys_values_and_arrays() {
        let key = "key\"\\\n";
        let value = "value\"\\\n";
        let values = vec![value.to_owned(), String::from("other")];

        assert_eq!(parses(&string_map([(key, value)]))[key].as_str(), Some(value));
        assert_eq!(
            parses(&string_array_map([(key, values.as_slice())]))[key]
                .as_array()
                .and_then(|items| items[0].as_str()),
            Some(value)
        );
    }
}
