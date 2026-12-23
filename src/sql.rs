//! Building SQL text: identifiers, literals and table definitions.

use anyhow::{Context as _, Result, ensure};
use mysql_async::{Column, Value, consts::ColumnType};

pub fn quote_identifier(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

pub fn quote_string(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len() + 2);
    push_quoted(&mut out, text.as_bytes());
    String::from_utf8(out).expect("escaping keeps UTF-8 valid")
}

/// How a column's values must be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Plain,
    /// Bytes without a character set, which need a `_binary` marker.
    Binary,
    /// A date without a time of day.
    Date,
}

impl Encoding {
    pub fn of(column: &Column) -> Self {
        const BINARY_CHARSET: u16 = 63;
        match column.column_type() {
            ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => Encoding::Date,
            // These also report the binary character set, but take plain text.
            ColumnType::MYSQL_TYPE_JSON
            | ColumnType::MYSQL_TYPE_DECIMAL
            | ColumnType::MYSQL_TYPE_NEWDECIMAL => Encoding::Plain,
            _ if column.character_set() == BINARY_CHARSET => Encoding::Binary,
            _ => Encoding::Plain,
        }
    }
}

/// Appends `value` as a literal. Assumes backslash escapes are enabled.
pub fn push_literal(out: &mut Vec<u8>, value: &Value, encoding: Encoding) {
    match value {
        Value::NULL => out.extend_from_slice(b"NULL"),
        Value::Bytes(bytes) => {
            if encoding == Encoding::Binary {
                out.extend_from_slice(b"_binary");
            }
            push_quoted(out, bytes);
        }
        Value::Int(number) => out.extend_from_slice(number.to_string().as_bytes()),
        Value::UInt(number) => out.extend_from_slice(number.to_string().as_bytes()),
        // The exponent form is the shortest text that reads back exactly.
        // MySQL parses it as a double, so it is written as one: the shortest
        // text for the largest FLOAT would otherwise be just out of range.
        Value::Float(number) => {
            out.extend_from_slice(format!("{:e}", f64::from(*number)).as_bytes());
        }
        Value::Double(number) => out.extend_from_slice(format!("{number:e}").as_bytes()),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            let mut text = format!("'{year:04}-{month:02}-{day:02}");
            if encoding != Encoding::Date {
                text += &format!(" {hour:02}:{minute:02}:{second:02}");
                if *micros != 0 {
                    text += &format!(".{micros:06}");
                }
            }
            text.push('\'');
            out.extend_from_slice(text.as_bytes());
        }
        Value::Time(negative, days, hours, minutes, seconds, micros) => {
            let sign = if *negative { "-" } else { "" };
            let hours = days * 24 + u32::from(*hours);
            let mut text = format!("'{sign}{hours:02}:{minutes:02}:{seconds:02}");
            if *micros != 0 {
                text += &format!(".{micros:06}");
            }
            text.push('\'');
            out.extend_from_slice(text.as_bytes());
        }
    }
}

fn push_quoted(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'\'');
    for &byte in bytes {
        match byte {
            0 => out.extend_from_slice(b"\\0"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            0x1a => out.extend_from_slice(b"\\Z"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\'' => out.extend_from_slice(b"\\'"),
            _ => out.push(byte),
        }
    }
    out.push(b'\'');
}

/// A table definition prepared for loading under a temporary name.
#[derive(Debug, PartialEq)]
pub struct StagingDefinition {
    pub create: String,
    /// Constraints to add once the table has its final name. Their names are
    /// unique per database, so they would clash with the table being replaced.
    pub deferred: Vec<String>,
}

/// Rewrites `SHOW CREATE TABLE` output, which has one column, key or
/// constraint per line.
pub fn staging_definition(ddl: &str, table: &str, staging: &str) -> Result<StagingDefinition> {
    let mut lines = ddl.split('\n');
    let first = lines.next().unwrap_or_default();
    ensure!(
        first == format!("CREATE TABLE {} (", quote_identifier(table)),
        "unexpected definition of table {table}"
    );

    let mut items: Vec<String> = Vec::new();
    let mut deferred = Vec::new();
    let mut tail: Vec<&str> = Vec::new();
    for line in lines {
        if !tail.is_empty() || line.starts_with(')') {
            tail.push(line);
            continue;
        }
        let item = line.trim_start().trim_end_matches(',');
        match parse_constraint(item) {
            // MySQL renames these together with the table.
            Some((name, rest)) if rest.starts_with("CHECK") && is_generated_check(&name, table) => {
                let number = &name[table.len()..];
                let renamed = quote_identifier(&format!("{staging}{number}"));
                let comma = if line.ends_with(',') { "," } else { "" };
                items.push(format!("  CONSTRAINT {renamed} {rest}{comma}"));
            }
            Some((_, rest)) if rest.starts_with("FOREIGN KEY") || rest.starts_with("CHECK") => {
                deferred.push(item.to_string());
            }
            _ => items.push(line.to_string()),
        }
    }
    ensure!(!tail.is_empty(), "unexpected definition of table {table}");
    let last = items.last_mut().with_context(|| format!("table {table} has no columns"))?;
    if last.ends_with(',') {
        last.pop();
    }

    let create = format!(
        "CREATE TABLE {} (\n{}\n{}",
        quote_identifier(staging),
        items.join("\n"),
        tail.join("\n")
    );
    Ok(StagingDefinition { create, deferred })
}

/// Splits ``CONSTRAINT `name` REST`` into the unquoted name and the rest.
fn parse_constraint(item: &str) -> Option<(String, &str)> {
    let quoted = item.strip_prefix("CONSTRAINT `")?;
    let mut name = String::new();
    let mut characters = quoted.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if character != '`' {
            name.push(character);
        } else if characters.next_if(|(_, next)| *next == '`').is_some() {
            name.push('`');
        } else {
            return Some((name, quoted[index + 1..].trim_start()));
        }
    }
    None
}

fn is_generated_check(name: &str, table: &str) -> bool {
    name.strip_prefix(table)
        .and_then(|rest| rest.strip_prefix("_chk_"))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Removes ``DEFINER=`user`@`host` ``, an account the destination may not have.
pub fn without_definer(statement: &str) -> String {
    let Some(rest) = statement.strip_prefix("CREATE DEFINER=") else {
        return statement.to_string();
    };
    let mut quoted = false;
    for (index, character) in rest.char_indices() {
        match character {
            '`' => quoted = !quoted,
            ' ' if !quoted => return format!("CREATE{}", &rest[index..]),
            _ => {}
        }
    }
    statement.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal(value: Value, encoding: Encoding) -> String {
        let mut out = Vec::new();
        push_literal(&mut out, &value, encoding);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn writes_literals() {
        use Encoding::*;
        assert_eq!(literal(Value::NULL, Plain), "NULL");
        assert_eq!(literal(Value::Bytes(b"it's \\ \n\0".to_vec()), Plain), r"'it\'s \\ \n\0'");
        assert_eq!(literal(Value::Bytes(b"a".to_vec()), Binary), "_binary'a'");
        assert_eq!(literal(Value::Float(f32::MAX), Plain), "3.4028234663852886e38");
        assert_eq!(literal(Value::Date(2026, 1, 2, 0, 0, 0, 0), Date), "'2026-01-02'");
        assert_eq!(literal(Value::Date(2026, 1, 2, 3, 4, 5, 60), Plain), "'2026-01-02 03:04:05.000060'");
        assert_eq!(literal(Value::Time(true, 34, 22, 59, 59, 0), Plain), "'-838:59:59'");
    }

    #[test]
    fn defers_constraints_with_database_wide_names() {
        let ddl = "CREATE TABLE `orders` (\n  `id` int NOT NULL,\n  PRIMARY KEY (`id`),\n  \
                   CONSTRAINT `fk``1` FOREIGN KEY (`id`) REFERENCES `users` (`id`),\n  \
                   CONSTRAINT `positive` CHECK ((`id` > 0)),\n  \
                   CONSTRAINT `orders_chk_1` CHECK ((`id` > 1))\n) ENGINE=InnoDB";
        let definition = staging_definition(ddl, "orders", "_copydb_0").unwrap();
        assert_eq!(
            definition.create,
            "CREATE TABLE `_copydb_0` (\n  `id` int NOT NULL,\n  PRIMARY KEY (`id`),\n  \
             CONSTRAINT `_copydb_0_chk_1` CHECK ((`id` > 1))\n) ENGINE=InnoDB"
        );
        assert_eq!(
            definition.deferred,
            [
                "CONSTRAINT `fk``1` FOREIGN KEY (`id`) REFERENCES `users` (`id`)",
                "CONSTRAINT `positive` CHECK ((`id` > 0))"
            ]
        );
    }

    #[test]
    fn removes_a_trailing_comma_left_by_a_deferred_constraint() {
        let ddl = "CREATE TABLE `a` (\n  `id` int,\n  CONSTRAINT `f` FOREIGN KEY (`id`) REFERENCES `b` (`id`)\n)";
        let definition = staging_definition(ddl, "a", "s").unwrap();
        assert_eq!(definition.create, "CREATE TABLE `s` (\n  `id` int\n)");
    }

    #[test]
    fn strips_the_definer() {
        assert_eq!(
            without_definer("CREATE DEFINER=`a b`@`%` TRIGGER `t` BEFORE INSERT"),
            "CREATE TRIGGER `t` BEFORE INSERT"
        );
    }
}
