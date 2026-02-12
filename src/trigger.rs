use pgrx::prelude::*;

/// Install AFTER INSERT OR UPDATE triggers on a table that has claw columns.
///
/// Discovers the primary key and claw-typed columns automatically.
#[pg_extern]
fn claw_watch(table: pgrx::pg_sys::Oid) -> String {
    let table_oid = table;

    // Get table name for messages
    let table_name: String = Spi::get_one_with_args(
        "SELECT relname::text FROM pg_class WHERE oid = $1",
        vec![(PgBuiltInOids::OIDOID.oid(), table_oid.into_datum())],
    )
    .expect("SPI failed")
    .expect("table not found");

    // Get primary key columns
    let pk_columns: Vec<String> = Spi::connect(|client| {
        let mut cols = Vec::new();
        let result = client.select(
            "SELECT a.attname::text
             FROM pg_index i
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)
             WHERE i.indrelid = $1 AND i.indisprimary
             ORDER BY a.attnum",
            None,
            Some(vec![(PgBuiltInOids::OIDOID.oid(), table_oid.into_datum())]),
        ).expect("SPI select failed");
        for row in result {
            if let Some(name) = row.get::<String>(1).expect("get col failed") {
                cols.push(name);
            }
        }
        cols
    });

    if pk_columns.is_empty() {
        pgrx::error!("claw_watch requires the table to have a primary key");
    }

    // Get columns of type claw
    let claw_columns: Vec<String> = Spi::connect(|client| {
        let mut cols = Vec::new();
        let result = client.select(
            "SELECT a.attname::text
             FROM pg_attribute a
             JOIN pg_type t ON t.oid = a.atttypid
             WHERE a.attrelid = $1
               AND t.typname = 'claw'
               AND a.attnum > 0
               AND NOT a.attisdropped",
            None,
            Some(vec![(PgBuiltInOids::OIDOID.oid(), table_oid.into_datum())]),
        ).expect("SPI select failed");
        for row in result {
            if let Some(name) = row.get::<String>(1).expect("get col failed") {
                cols.push(name);
            }
        }
        cols
    });

    if claw_columns.is_empty() {
        pgrx::error!("table '{}' has no columns of type claw", table_name);
    }

    // Register in claw.watched
    let pk_arr = format!(
        "ARRAY[{}]",
        pk_columns
            .iter()
            .map(|c| format!("'{}'", c.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",")
    );
    let claw_arr = format!(
        "ARRAY[{}]",
        claw_columns
            .iter()
            .map(|c| format!("'{}'", c.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",")
    );

    Spi::run(&format!(
        "INSERT INTO claw.watched (table_oid, pk_columns, claw_columns)
         VALUES ({}, {}, {})
         ON CONFLICT (table_oid) DO UPDATE
         SET pk_columns = EXCLUDED.pk_columns,
             claw_columns = EXCLUDED.claw_columns",
        table_oid.as_u32(),
        pk_arr,
        claw_arr
    ))
    .expect("failed to register watched table");

    // Create the trigger
    let trigger_name = format!("_claw_trigger_{}", table_name);

    Spi::run(&format!(
        "DROP TRIGGER IF EXISTS {} ON {}",
        trigger_name,
        table_name
    ))
    .expect("failed to drop old trigger");

    Spi::run(&format!(
        "CREATE TRIGGER {}
         AFTER INSERT OR UPDATE ON {}
         FOR EACH ROW
         EXECUTE FUNCTION claw._trigger_fn()",
        trigger_name, table_name
    ))
    .expect("failed to create trigger");

    format!(
        "watching '{}': pk=[{}], claw=[{}]",
        table_name,
        pk_columns.join(", "),
        claw_columns.join(", ")
    )
}

/// Remove triggers from a watched table.
#[pg_extern]
fn claw_unwatch(table: pgrx::pg_sys::Oid) -> String {
    let table_oid = table;

    let table_name: String = Spi::get_one_with_args(
        "SELECT relname::text FROM pg_class WHERE oid = $1",
        vec![(PgBuiltInOids::OIDOID.oid(), table_oid.into_datum())],
    )
    .expect("SPI failed")
    .expect("table not found");

    let trigger_name = format!("_claw_trigger_{}", table_name);

    Spi::run(&format!(
        "DROP TRIGGER IF EXISTS {} ON {}",
        trigger_name, table_name
    ))
    .expect("failed to drop trigger");

    Spi::run(&format!(
        "DELETE FROM claw.watched WHERE table_oid = {}",
        table_oid.as_u32()
    ))
    .expect("failed to remove from watched");

    format!("unwatched '{}'", table_name)
}

// The actual trigger function is defined in SQL (see extension SQL file)
// because pgrx trigger support works best with plpgsql for dynamic row access.
// The SQL trigger function serializes the row and inserts into claw.queue.
