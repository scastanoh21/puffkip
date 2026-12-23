//! SQLite persistence for the bounded learning history.
//!
//! The caller owns the schema and transaction. This module performs only DML,
//! updates rows that actually changed and validates every stored value it reads.
use super::{
    Data, Setting, Work,
    model::{History, Sample},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

const PROJECT: &str = "";
const MODE_KEY: &str = "learning.mode";
const QUALIFIED_KEY: &str = "learning.qualified";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_peaks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    high_water: Option<u64>,
}

pub(super) fn write(c: &Connection, data: &Data) -> io::Result<()> {
    let mode = serde_json::to_string(&data.mode)?;
    let qualified = if data.qualified.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&data.qualified)?)
    };
    let history = serde_json::to_value(&data.history)?;
    let (profiles, samples) = target_rows(&history)?;

    let current_mode = meta_value(c, MODE_KEY)?;
    if current_mode.as_deref() != Some(mode.as_str()) {
        put_meta(c, MODE_KEY, &mode)?;
    }
    let current_qualified = meta_value(c, QUALIFIED_KEY)?;
    if let Some(value) = qualified {
        if current_qualified.as_deref() != Some(value.as_str()) {
            put_meta(c, QUALIFIED_KEY, &value)?;
        }
    } else if current_qualified.is_some() {
        c.execute("DELETE FROM meta WHERE key = ?1", params![QUALIFIED_KEY])
            .map_err(db)?;
    }

    let current_profiles = stored_profiles(c)?;
    for (work, value) in &profiles {
        match current_profiles.get(work) {
            Some(existing) if existing == value => {}
            Some(_) => {
                c.execute(
                    "UPDATE profiles SET data = ?1 WHERE project = ?2 AND work = ?3",
                    params![value.as_str(), PROJECT, work.as_str()],
                )
                .map_err(db)?;
            }
            None => {
                c.execute(
                    "INSERT INTO profiles(project, work, data) VALUES (?1, ?2, ?3)",
                    params![PROJECT, work.as_str(), value.as_str()],
                )
                .map_err(db)?;
            }
        }
    }
    for work in current_profiles.keys() {
        if !profiles.contains_key(work) {
            c.execute(
                "DELETE FROM profiles WHERE project = ?1 AND work = ?2",
                params![PROJECT, work.as_str()],
            )
            .map_err(db)?;
        }
    }

    let current_samples = stored_samples(c)?;
    for ((work, slot), value) in &samples {
        let key = (work.clone(), *slot);
        match current_samples.get(&key) {
            Some(existing) if existing == value => {}
            Some(_) => {
                c.execute(
                    "UPDATE samples SET data = ?1 WHERE project = ?2 AND work = ?3 AND slot = ?4",
                    params![value.as_str(), PROJECT, work.as_str(), *slot],
                )
                .map_err(db)?;
            }
            None => {
                c.execute(
                    "INSERT INTO samples(project, work, slot, data) VALUES (?1, ?2, ?3, ?4)",
                    params![PROJECT, work.as_str(), *slot, value.as_str()],
                )
                .map_err(db)?;
            }
        }
    }
    for (work, slot) in current_samples.keys() {
        if !samples.contains_key(&(work.clone(), *slot)) {
            c.execute(
                "DELETE FROM samples WHERE project = ?1 AND work = ?2 AND slot = ?3",
                params![PROJECT, work.as_str(), *slot],
            )
            .map_err(db)?;
        }
    }
    Ok(())
}

pub(super) fn read(c: &Connection) -> io::Result<Data> {
    let mode_value = meta_value(c, MODE_KEY)?;
    let qualified_value = meta_value(c, QUALIFIED_KEY)?;
    let profiles = read_profiles(c)?;
    let samples = read_samples(c)?;
    let has_data = !profiles.is_empty() || !samples.is_empty() || qualified_value.is_some();
    let mode = match mode_value {
        Some(raw) => decode_mode(&raw)?,
        None if has_data => return Err(invalid("missing learning mode")),
        None => Setting::default(),
    };
    let qualified = match qualified_value {
        Some(raw) => decode_qualified(&raw)?,
        None => BTreeSet::new(),
    };

    let mut rows = serde_json::Map::new();
    for (work, values) in samples {
        let values = values
            .into_iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        rows.insert(work_key(work)?, Value::Array(values));
    }
    let mut peaks = serde_json::Map::new();
    let mut high_water = serde_json::Map::new();
    for (work, profile) in profiles {
        let key = work_key(work)?;
        if let Some(peak) = profile.max_peaks {
            peaks.insert(key.clone(), Value::from(peak));
        }
        if let Some(water) = profile.high_water {
            high_water.insert(key, Value::from(water));
        }
    }
    let history = serde_json::json!({
        "rows": Value::Object(rows),
        "max_peaks": Value::Object(peaks),
        "high_water": Value::Object(high_water),
    });
    let history = serde_json::from_value::<History>(history)
        .map_err(|_| invalid("invalid learning history"))?;
    Ok(Data {
        mode,
        history,
        qualified,
    })
}

type Rows = (BTreeMap<String, String>, BTreeMap<(String, i64), String>);
fn target_rows(history: &Value) -> io::Result<Rows> {
    let object = history
        .as_object()
        .ok_or_else(|| invalid("invalid learning history"))?;
    let rows = object
        .get("rows")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("invalid learning rows"))?;
    let peaks = object
        .get("max_peaks")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("invalid learning peaks"))?;
    let high_water = object
        .get("high_water")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("invalid learning high water"))?;

    let mut profiles: BTreeMap<Work, ProfileData> = BTreeMap::new();
    for (name, value) in peaks {
        let work = parse_work(name)?;
        let peak = serde_json::from_value::<u64>(value.clone())
            .map_err(|_| invalid("invalid learning peak"))?;
        profiles.entry(work).or_default().max_peaks = Some(peak);
    }
    for (name, value) in high_water {
        let work = parse_work(name)?;
        let water = serde_json::from_value::<u64>(value.clone())
            .map_err(|_| invalid("invalid learning high water"))?;
        profiles.entry(work).or_default().high_water = Some(water);
    }
    let mut profile_rows = BTreeMap::new();
    for (work, profile) in profiles {
        profile_rows.insert(work_key(work)?, serde_json::to_string(&profile)?);
    }

    let mut sample_rows = BTreeMap::new();
    for (name, value) in rows {
        let work = work_key(parse_work(name)?)?;
        let samples = value
            .as_array()
            .ok_or_else(|| invalid("invalid learning samples"))?;
        for (slot, sample) in samples.iter().enumerate() {
            let slot = i64::try_from(slot).map_err(|_| invalid("too many learning samples"))?;
            sample_rows.insert((work.clone(), slot), serde_json::to_string(sample)?);
        }
    }
    Ok((profile_rows, sample_rows))
}

fn read_profiles(c: &Connection) -> io::Result<BTreeMap<Work, ProfileData>> {
    let mut stmt = c
        .prepare("SELECT work, data FROM profiles WHERE project = ?1 ORDER BY work")
        .map_err(db)?;
    let rows = stmt
        .query_map(params![PROJECT], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(db)?;
    let mut profiles = BTreeMap::new();
    for row in rows {
        let (work, raw) = row.map_err(db)?;
        let work = parse_work(&work)?;
        let profile = parse_profile(&raw)?;
        if profiles.insert(work, profile).is_some() {
            return Err(invalid("duplicate learning profile"));
        }
    }
    Ok(profiles)
}

fn read_samples(c: &Connection) -> io::Result<BTreeMap<Work, Vec<Sample>>> {
    let mut stmt = c
        .prepare("SELECT work, slot, data FROM samples WHERE project = ?1 ORDER BY work, slot")
        .map_err(db)?;
    let rows = stmt
        .query_map(params![PROJECT], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(db)?;
    let mut samples: BTreeMap<Work, Vec<Sample>> = BTreeMap::new();
    let mut current: Option<(String, i64)> = None;
    for row in rows {
        let (work_name, slot, raw) = row.map_err(db)?;
        if slot < 0 {
            return Err(invalid("negative learning sample slot"));
        }
        let expected = match &current {
            Some((name, next)) if name == &work_name => *next,
            _ => 0,
        };
        if slot != expected {
            return Err(invalid("non-contiguous learning sample slot"));
        }
        current = Some((
            work_name.clone(),
            expected
                .checked_add(1)
                .ok_or_else(|| invalid("invalid learning sample slot"))?,
        ));
        let work = parse_work(&work_name)?;
        let sample = parse_sample(&raw)?;
        samples.entry(work).or_default().push(sample);
    }
    Ok(samples)
}

fn parse_profile(raw: &str) -> io::Result<ProfileData> {
    let profile: ProfileData = serde_json::from_str(raw)
        .map_err(|error| invalid(format!("invalid learning profile: {error}")))?;
    if profile.max_peaks.is_none() && profile.high_water.is_none() {
        return Err(invalid("empty learning profile"));
    }
    Ok(profile)
}

fn parse_sample(raw: &str) -> io::Result<Sample> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| invalid(format!("invalid learning sample: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid("invalid learning sample"))?;
    const FIELDS: [&str; 5] = [
        "peak_bytes",
        "duration_ms",
        "readings",
        "complete",
        "success",
    ];
    if object.len() != FIELDS.len() || !FIELDS.iter().all(|field| object.contains_key(*field)) {
        return Err(invalid("invalid learning sample fields"));
    }
    serde_json::from_value(value)
        .map_err(|error| invalid(format!("invalid learning sample: {error}")))
}

fn decode_mode(raw: &str) -> io::Result<Setting> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| invalid(format!("invalid learning mode: {error}")))?;
    if !value.is_string() {
        return Err(invalid("invalid learning mode"));
    }
    serde_json::from_value(value).map_err(|_| invalid("invalid learning mode"))
}

fn decode_qualified(raw: &str) -> io::Result<BTreeSet<Work>> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| invalid(format!("invalid learning qualified set: {error}")))?;
    let array = value
        .as_array()
        .ok_or_else(|| invalid("invalid learning qualified set"))?;
    let mut qualified = BTreeSet::new();
    for entry in array {
        if !entry.is_string() {
            return Err(invalid("invalid learning qualified work"));
        }
        let work = serde_json::from_value::<Work>(entry.clone())
            .map_err(|_| invalid("invalid learning qualified work"))?;
        if !qualified.insert(work) {
            return Err(invalid("duplicate learning qualified work"));
        }
    }
    Ok(qualified)
}

fn meta_value(c: &Connection, key: &str) -> io::Result<Option<String>> {
    c.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(db)
}

fn put_meta(c: &Connection, key: &str, value: &str) -> io::Result<()> {
    c.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(db)?;
    Ok(())
}

fn stored_profiles(c: &Connection) -> io::Result<BTreeMap<String, String>> {
    let mut stmt = c
        .prepare("SELECT work, data FROM profiles WHERE project = ?1")
        .map_err(db)?;
    let rows = stmt
        .query_map(params![PROJECT], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(db)?;
    let mut profiles = BTreeMap::new();
    for row in rows {
        let (work, data) = row.map_err(db)?;
        profiles.insert(work, data);
    }
    Ok(profiles)
}

fn stored_samples(c: &Connection) -> io::Result<BTreeMap<(String, i64), String>> {
    let mut stmt = c
        .prepare("SELECT work, slot, data FROM samples WHERE project = ?1")
        .map_err(db)?;
    let rows = stmt
        .query_map(params![PROJECT], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(db)?;
    let mut samples = BTreeMap::new();
    for row in rows {
        let (work, slot, data) = row.map_err(db)?;
        samples.insert((work, slot), data);
    }
    Ok(samples)
}

fn work_key(work: Work) -> io::Result<String> {
    match serde_json::to_value(work)? {
        Value::String(name) => Ok(name),
        _ => Err(invalid("invalid learning work")),
    }
}

fn parse_work(name: &str) -> io::Result<Work> {
    serde_json::from_value::<Work>(Value::String(name.to_owned()))
        .map_err(|_| invalid(format!("invalid learning work {name:?}")))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn db(error: rusqlite::Error) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE profiles(project TEXT, work TEXT, data TEXT, PRIMARY KEY(project, work));
             CREATE TABLE samples(project TEXT, work TEXT, slot INTEGER, data TEXT, PRIMARY KEY(project, work, slot));",
        )
        .unwrap();
        c
    }

    fn trusted(peak: u64, duration_ms: u64) -> Sample {
        Sample {
            peak_bytes: Some(peak),
            duration_ms,
            readings: 3,
            complete: true,
            success: true,
            exited: false,
        }
    }

    fn fixture() -> Data {
        let mut history = History::default();
        for index in 1..=5u64 {
            history.observe(Work::Typecheck, trusted(index * 1_000, index * 10));
        }
        history.observe(
            Work::Lint,
            Sample {
                peak_bytes: Some(900),
                duration_ms: 5,
                readings: 0,
                complete: false,
                success: false,
                exited: false,
            },
        );
        history.observe(Work::Test, trusted(400, 20));
        Data {
            mode: Setting::Apply,
            history,
            qualified: BTreeSet::from([Work::Typecheck]),
        }
    }

    fn assert_same(left: &Data, right: &Data) {
        assert_eq!(left.mode, right.mode);
        assert_eq!(left.qualified, right.qualified);
        assert_eq!(
            serde_json::to_value(&left.history).unwrap(),
            serde_json::to_value(&right.history).unwrap()
        );
    }

    fn persist(c: &mut Connection, data: &Data) {
        let tx = c.transaction().unwrap();
        write(&tx, data).unwrap();
        tx.commit().unwrap();
    }

    fn count(c: &Connection, table: &str) -> i64 {
        c.query_row(&format!("SELECT COUNT(*) FROM {table}"), params![], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn audit(c: &Connection) -> Vec<String> {
        let mut stmt = c.prepare("SELECT kind FROM audit ORDER BY rowid").unwrap();
        stmt.query_map(params![], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn assert_invalid(c: &Connection, label: &str) {
        match read(c) {
            Ok(_) => panic!("accepted invalid {label}"),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{label}: {error}"),
        }
    }

    #[test]
    fn fresh_database_reads_default() {
        let c = database();
        let loaded = read(&c).unwrap();
        assert_same(&loaded, &Data::default());
    }

    #[test]
    fn full_roundtrip_uses_global_project_and_prefixed_meta() {
        let mut c = database();
        let data = fixture();
        persist(&mut c, &data);

        let loaded = read(&c).unwrap();
        assert_same(&loaded, &data);

        let mut stmt = c.prepare("SELECT key FROM meta ORDER BY key").unwrap();
        let keys = stmt
            .query_map(params![], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|key| key.starts_with("learning")));

        let mut stmt = c
            .prepare(
                "SELECT DISTINCT project FROM profiles \
                 UNION SELECT DISTINCT project FROM samples ORDER BY project",
            )
            .unwrap();
        let projects = stmt
            .query_map(params![], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(projects, vec![String::new()]);
    }

    #[test]
    fn write_stays_inside_caller_transaction() {
        let mut c = database();
        let data = fixture();
        let tx = c.transaction().unwrap();
        write(&tx, &data).unwrap();
        tx.rollback().unwrap();

        let loaded = read(&c).unwrap();
        assert_same(&loaded, &Data::default());
        assert_eq!(count(&c, "meta"), 0);
        assert_eq!(count(&c, "profiles"), 0);
        assert_eq!(count(&c, "samples"), 0);
    }

    #[test]
    fn clear_removes_history_and_qualified_but_keeps_mode() {
        let mut c = database();
        persist(&mut c, &fixture());
        let cleared = Data {
            mode: Setting::Apply,
            ..Data::default()
        };
        persist(&mut c, &cleared);

        let loaded = read(&c).unwrap();
        assert_same(&loaded, &cleared);
        assert!(loaded.history.rows(Work::Typecheck).is_empty());
        assert_eq!(count(&c, "profiles"), 0);
        assert_eq!(count(&c, "samples"), 0);
        assert_eq!(meta_value(&c, QUALIFIED_KEY).unwrap(), None);
        assert_eq!(
            meta_value(&c, MODE_KEY).unwrap().as_deref(),
            Some("\"apply\"")
        );
    }

    #[test]
    fn incremental_writes_touch_only_changed_rows() {
        let mut c = database();
        c.execute_batch(
            "CREATE TABLE audit(kind TEXT NOT NULL);
             CREATE TRIGGER profiles_ins AFTER INSERT ON profiles BEGIN INSERT INTO audit VALUES('pi:' || NEW.work); END;
             CREATE TRIGGER profiles_upd AFTER UPDATE ON profiles BEGIN INSERT INTO audit VALUES('pu:' || NEW.work); END;
             CREATE TRIGGER profiles_del AFTER DELETE ON profiles BEGIN INSERT INTO audit VALUES('pd:' || OLD.work); END;
             CREATE TRIGGER samples_ins AFTER INSERT ON samples BEGIN INSERT INTO audit VALUES('si:' || NEW.work || ':' || NEW.slot); END;
             CREATE TRIGGER samples_upd AFTER UPDATE ON samples BEGIN INSERT INTO audit VALUES('su:' || NEW.work || ':' || NEW.slot); END;
             CREATE TRIGGER samples_del AFTER DELETE ON samples BEGIN INSERT INTO audit VALUES('sd:' || OLD.work || ':' || OLD.slot); END;",
        )
        .unwrap();
        let data = fixture();
        persist(&mut c, &data);
        c.execute("DELETE FROM audit", params![]).unwrap();

        persist(&mut c, &data);
        assert!(audit(&c).is_empty());

        let mut changed_sample = data.clone();
        let mut history = serde_json::to_value(&changed_sample.history).unwrap();
        history["rows"]["typecheck"][0]["duration_ms"] = Value::from(999u64);
        changed_sample.history = serde_json::from_value(history).unwrap();
        persist(&mut c, &changed_sample);
        assert_eq!(audit(&c), vec!["su:typecheck:0".to_owned()]);
        c.execute("DELETE FROM audit", params![]).unwrap();

        let mut changed_profile = changed_sample.clone();
        let mut history = serde_json::to_value(&changed_profile.history).unwrap();
        history["max_peaks"]["lint"] = Value::from(1_000u64);
        changed_profile.history = serde_json::from_value(history).unwrap();
        persist(&mut c, &changed_profile);
        assert_eq!(audit(&c), vec!["pu:lint".to_owned()]);
        c.execute("DELETE FROM audit", params![]).unwrap();

        let mut appended = changed_profile.clone();
        appended.history.observe(Work::Test, trusted(300, 15));
        persist(&mut c, &appended);
        assert_eq!(audit(&c), vec!["si:test:1".to_owned()]);
        assert_same(&read(&c).unwrap(), &appended);
    }

    #[test]
    fn other_projects_are_ignored_and_preserved() {
        let mut c = database();
        c.execute_batch(
            r#"INSERT INTO profiles(project, work, data) VALUES ('other', 'typecheck', '{"max_peaks":1}');
               INSERT INTO samples(project, work, slot, data) VALUES ('other', 'typecheck', 0, '{}');"#,
        )
        .unwrap();
        let data = fixture();
        persist(&mut c, &data);
        assert_same(&read(&c).unwrap(), &data);
        assert_eq!(
            c.query_row(
                "SELECT COUNT(*) FROM profiles WHERE project = 'other'",
                params![],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            c.query_row(
                "SELECT COUNT(*) FROM samples WHERE project = 'other'",
                params![],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );

        let cleared = Data {
            mode: Setting::Apply,
            ..Data::default()
        };
        persist(&mut c, &cleared);
        assert_same(&read(&c).unwrap(), &cleared);
        assert_eq!(
            c.query_row(
                "SELECT COUNT(*) FROM profiles WHERE project = 'other'",
                params![],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            c.query_row(
                "SELECT COUNT(*) FROM samples WHERE project = 'other'",
                params![],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn invalid_stored_values_are_rejected() {
        let corruptions = [
            (
                "mode",
                r#"UPDATE meta SET value = '"bogus"' WHERE key = 'learning.mode'"#,
            ),
            (
                "mode type",
                r#"UPDATE meta SET value = '1' WHERE key = 'learning.mode'"#,
            ),
            (
                "missing mode",
                "DELETE FROM meta WHERE key = 'learning.mode'",
            ),
            (
                "qualified json",
                r#"UPDATE meta SET value = 'not-json' WHERE key = 'learning.qualified'"#,
            ),
            (
                "qualified work",
                r#"UPDATE meta SET value = '["bogus"]' WHERE key = 'learning.qualified'"#,
            ),
            (
                "qualified duplicate",
                r#"UPDATE meta SET value = '["lint","lint"]' WHERE key = 'learning.qualified'"#,
            ),
            (
                "profile json",
                "UPDATE profiles SET data = 'not-json' WHERE work = 'test'",
            ),
            (
                "profile empty",
                "UPDATE profiles SET data = '{}' WHERE work = 'test'",
            ),
            (
                "profile type",
                r#"UPDATE profiles SET data = '{"high_water":-1}' WHERE work = 'test'"#,
            ),
            (
                "profile extra",
                r#"UPDATE profiles SET data = '{"high_water":1,"extra":2}' WHERE work = 'test'"#,
            ),
            (
                "profile work",
                "UPDATE profiles SET work = 'bogus' WHERE work = 'test'",
            ),
            (
                "sample json",
                "UPDATE samples SET data = 'not-json' WHERE work = 'test' AND slot = 0",
            ),
            (
                "sample fields",
                r#"UPDATE samples SET data = '{"peak_bytes":1}' WHERE work = 'test' AND slot = 0"#,
            ),
            (
                "sample extra",
                r#"UPDATE samples SET data = '{"peak_bytes":1,"duration_ms":1,"readings":3,"complete":true,"success":true,"extra":1}' WHERE work = 'test' AND slot = 0"#,
            ),
            (
                "sample type",
                r#"UPDATE samples SET data = '{"peak_bytes":"1","duration_ms":1,"readings":3,"complete":true,"success":true}' WHERE work = 'test' AND slot = 0"#,
            ),
            (
                "sample work",
                "UPDATE samples SET work = 'bogus' WHERE work = 'test' AND slot = 0",
            ),
            (
                "negative slot",
                "UPDATE samples SET slot = -1 WHERE work = 'test' AND slot = 0",
            ),
            (
                "slot gap",
                "UPDATE samples SET slot = 5 WHERE work = 'test' AND slot = 0",
            ),
        ];
        for (label, sql) in corruptions {
            let mut c = database();
            persist(&mut c, &fixture());
            c.execute_batch(sql).unwrap();
            assert_invalid(&c, label);
        }
    }
}
