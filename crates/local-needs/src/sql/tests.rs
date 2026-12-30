use super::*;

const CREATE: &str =
    "-- ever: expand\nCREATE TABLE notes(id INTEGER PRIMARY KEY, label TEXT NOT NULL UNIQUE);";
const INSERT: &str = "INSERT INTO notes(label) VALUES (?1)";
const READ: &str = "SELECT id, label FROM notes ORDER BY id";

fn database(files: &[&str]) -> Database {
    Database {
        name: "DB".into(),
        path: None,
        migrations: files
            .iter()
            .enumerate()
            .map(|(i, f)| (format!("{i:04}.sql"), (*f).into()))
            .collect(),
    }
}

fn command(sql: &str) -> Query {
    Query {
        sql: sql.into(),
        args: vec![],
    }
}
fn add(label: &str) -> Query {
    Query {
        sql: INSERT.into(),
        args: vec![json!(label)],
    }
}

fn value(engine: &mut Engine, actions: Vec<Query>) -> Result<Value> {
    serde_json::from_slice(&engine.run(actions)?).map_err(|_| Fault::Invalid)
}

#[test]
fn values_are_bound_and_results_are_scoped_to_the_batch() -> Result<()> {
    let store = Engine::open(database(&[CREATE, "CREATE INDEX sorted ON notes(label)"]))?;
    let mut engine = store.lock().map_err(|_| Fault::Storage)?;
    let hostile = "two'); DELETE FROM notes;--";
    let result = value(&mut engine, vec![add("one"), add(hostile), command(READ)])?;
    assert_eq!(result[1]["meta"]["changes"], 1);
    assert_eq!(result[2]["meta"]["changes"], 0);
    assert_eq!(
        result[2]["results"],
        json!([{"id":1,"label":"one"},{"id":2,"label":hostile}])
    );
    assert!(engine.run(vec![add("three"), add("one")]).is_err());
    let result = value(
        &mut engine,
        vec![command("SELECT count(*) AS n FROM notes")],
    )?;
    assert_eq!(result[0]["results"][0]["n"], 2);
    Ok(())
}

#[test]
fn app_sql_cannot_change_schema_history_or_open_files() -> Result<()> {
    let store = Engine::open(database(&[CREATE]))?;
    let mut engine = store.lock().map_err(|_| Fault::Storage)?;
    for sql in [
        "ATTACH DATABASE ':memory:' AS extra",
        "VACUUM",
        "PRAGMA table_info(notes)",
        "BEGIN",
        "COMMIT",
        "SAVEPOINT something",
        "SELECT load_extension('never')",
        "DROP TABLE notes",
        "CREATE TEMP TABLE extra(x)",
        "ALTER TABLE notes ADD extra TEXT",
        "CREATE VIEW names AS SELECT label FROM notes",
        "UPDATE __Ever_Migrations SET path='elsewhere'",
        "DELETE FROM __ever_migrations",
        "SELECT digest FROM __ever_migrations",
        "SELECT * FROM sqlite_schema",
        "SELECT 1; SELECT 2",
        "SELECT ?1",
        "SELECT 1 AS x, 2 AS x",
        "EXPLAIN SELECT 1",
        "SELECT 9007199254740992",
        "SELECT x'FF'",
    ] {
        assert!(
            engine.run(vec![add("rollback"), command(sql)]).is_err(),
            "{sql}"
        );
        assert_eq!(
            value(&mut engine, vec![command(READ)])?[0]["results"],
            json!([])
        );
    }
    Ok(())
}

#[test]
fn migrations_accept_only_one_additive_statement_per_file() {
    for migration in [
        "-- ever: contract\nCREATE TABLE other(x)",
        "-- Ever: expand\nCREATE TABLE other(x)",
        "DELETE FROM notes",
        "PRAGMA journal_mode=OFF",
        "DROP TABLE notes",
        "CREATE TRIGGER hidden AFTER DELETE ON notes BEGIN DELETE FROM notes; END",
        "CREATE TABLE another(a); DROP TABLE notes",
        "CREATE TABLE derived AS SELECT * FROM notes",
        "CREATE UNIQUE INDEX sorted ON notes(label)",
        "CREATE VIRTUAL TABLE docs USING fts5(title)",
        "CREATE TABLE private(ref INTEGER REFERENCES __EVER_MIGRATIONS(position))",
    ] {
        assert!(
            Engine::open(database(&[CREATE, migration])).is_err(),
            "{migration}"
        );
    }
}

#[test]
fn exceeding_limits_rolls_back_the_batch_without_stalling_the_next_request() -> Result<()> {
    let store = Engine::open(database(&[CREATE]))?;
    let mut engine = store.lock().map_err(|_| Fault::Storage)?;
    for _ in 0..4 {
        let q = (0..16)
            .map(|i| add(&format!("{i}-{}", engine.conn.total_changes())))
            .collect();
        engine.run(q)?;
    }
    let many = "SELECT a.label FROM notes a, notes b";
    assert_eq!(
        engine.run(vec![add("extra"), command(many)]),
        Err(Fault::Limit("sql.rows"))
    );
    let costly = "SELECT count(*) FROM notes a,notes b,notes c,notes d";
    assert!(engine.run(vec![command(costly)]).is_err());
    assert_eq!(
        value(
            &mut engine,
            vec![command("SELECT count(*) AS n FROM notes")]
        )?[0]["results"][0]["n"],
        64
    );
    Ok(())
}
