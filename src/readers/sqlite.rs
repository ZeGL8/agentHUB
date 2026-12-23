//! SQLite 只读访问。

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Params, Row};
use serde_json::{Map, Value};

use crate::json::text_of;

/// 直接以只读模式打开；失败时显式报错，不复制活跃 WAL。
pub fn open_ro(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags).with_context(|| path.display().to_string())
}

pub fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    let sql = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?";
    Ok(conn.prepare(sql)?.exists([name])?)
}

pub fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?)")?;
    let names = stmt.query_map([table], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(names)
}

/// 每行转为「列名 → 值」，屏蔽各工具各版本之间列类型的差异。
pub fn rows(conn: &Connection, sql: &str, params: impl Params) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for_each_row(conn, sql, params, |row| {
        out.push(row);
        Ok(())
    })?;
    Ok(out)
}

pub fn for_each_row(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    mut handle: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(String::from).collect();
    let mut rows = stmt.query(params)?;
    while let Some(row) = rows.next()? {
        let cells = names.iter().enumerate().map(|(i, name)| Ok((name.clone(), cell(row, i)?)));
        handle(Value::Object(cells.collect::<Result<Map<_, _>>>()?))?;
    }
    Ok(())
}

/// 第一列的全部取值。
pub fn id_set(conn: &Connection, sql: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    let mut ids = HashSet::new();
    while let Some(row) = rows.next()? {
        ids.insert(text_of(Some(&cell(row, 0)?)));
    }
    Ok(ids)
}

fn cell(row: &Row, i: usize) -> Result<Value> {
    Ok(match row.get_ref(i)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(f) => f.into(),
        ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).into(),
    })
}
