//! Lo que se sabe de cada miembro, dato por dato, en SQLite, y el subcomando `load-profiles`.
//!
//! Cada dato dice a qué dimensión pertenece y de dónde salió. Las meets y actividades se guardan una
//! sola vez y cada persona se enlaza a ellas, así las coincidencias entre perfiles salen solas.

use anyhow::{bail, Context};
use serde::Deserialize;
use sqlx::{Sqlite, SqlitePool, Transaction};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

use super::{
    dimensions::{Event as KnownEvent, Fact as KnownFact, Knowledge},
    profile::{clean_nicknames, load_people},
    recall::normalize,
};

/// Datos que vienen del script `perfil`; se reemplazan en cada carga.
const SOURCE_IMPORT: &str = "import";

pub const SCHEMA: &[&str] = &[
    // Correcciones de nombres: aparte para que sobrevivan a una nueva carga de memory.json.
    "CREATE TABLE IF NOT EXISTS member_names (
        user_id INTEGER PRIMARY KEY,
        name TEXT,
        aliases TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS member_facts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL,
        dimension TEXT NOT NULL,
        text TEXT NOT NULL,
        about TEXT NOT NULL DEFAULT '',
        source TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'active',
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS member_facts_user ON member_facts (user_id, dimension)",
    // Quién ha dicho cada dato y qué día: lo que cuentan otros necesita repetirse.
    "CREATE TABLE IF NOT EXISTS fact_reports (
        fact_id INTEGER NOT NULL,
        reporter_id INTEGER NOT NULL,
        day TEXT NOT NULL,
        PRIMARY KEY (fact_id, reporter_id, day)
    )",
    "CREATE TABLE IF NOT EXISTS group_events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        event_key TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL,
        title TEXT NOT NULL,
        date TEXT NOT NULL,
        time TEXT NOT NULL,
        place TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS event_participation (
        event_id INTEGER NOT NULL,
        user_id INTEGER NOT NULL,
        status TEXT NOT NULL,
        source TEXT NOT NULL,
        PRIMARY KEY (event_id, user_id)
    )",
    // "Recuerdos" de cada perfil: los cambios que ha tenido.
    "CREATE TABLE IF NOT EXISTS profile_log (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL,
        text TEXT NOT NULL,
        created_at INTEGER NOT NULL
    )",
];

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Dimensions {
    especie: String,
    nombre_fursona: String,
    rasgos: Vec<String>,
    personalidad: String,
    relaciones: Vec<Relation>,
    chistes: String,
    apodos: Vec<String>,
    meets: Vec<Participation>,
    actividades: Vec<Participation>,
    actividades_improvisadas: Vec<(String, String)>,
    gustos: String,
    contradicciones: Vec<Contradiction>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Relation {
    with: String,
    how: String,
}

#[derive(Debug, Deserialize)]
struct Participation {
    event: Event,
    status: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Event {
    kind: String,
    title: String,
    date: Option<String>,
    time: String,
    place: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Contradiction {
    question: String,
}

/// Nombres conocidos de un miembro (de `member_profiles`).
#[derive(Debug, Default, Clone)]
struct Names {
    name: String,
    all: Vec<String>,
}

/// Quita de los chistes las palabras citadas que en realidad eran muletillas.
fn without_junk(jokes: &str, own: &[String], others: &[String]) -> String {
    let mut out = jokes.to_string();
    let quoted: Vec<&str> = jokes.split('\'').skip(1).step_by(2).collect();
    for word in quoted {
        if clean_nicknames(vec![word.to_string()], own, others).is_empty() {
            for pattern in [
                format!("'{word}', "),
                format!(", '{word}'"),
                format!("'{word}'"),
            ] {
                out = out.replace(&pattern, "");
            }
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Un dato: dimensión, texto y de quién o cuándo habla.
type Fact = (&'static str, String, String);

fn facts(d: &Dimensions, own: &Names, others: &[String]) -> Vec<Fact> {
    let mut out: Vec<Fact> = Vec::new();
    let mut add = |dimension: &'static str, text: &str, about: &str| {
        let text = text.trim();
        if !text.is_empty() {
            out.push((dimension, text.to_string(), about.to_string()));
        }
    };
    if d.especie != "desconocida" {
        add("especie", &d.especie, "");
    }
    add("nombre_fursona", &d.nombre_fursona, "");
    for trait_text in &d.rasgos {
        add("rasgo", trait_text, "");
    }
    let personality = if own.name.is_empty() {
        d.personalidad.clone()
    } else {
        d.personalidad
            .replace("Persona ", &format!("{} ", own.name))
    };
    add("personalidad", &personality, "");
    for r in &d.relaciones {
        add("relacion", &r.how, &r.with);
    }
    add("chiste", &without_junk(&d.chistes, &own.all, others), "");
    for nickname in clean_nicknames(d.apodos.clone(), &own.all, others) {
        add("apodo", &nickname, "");
    }
    add("gusto", &d.gustos, "");
    for (day, what) in &d.actividades_improvisadas {
        add("actividad", what, day);
    }
    for c in &d.contradicciones {
        add("contradiccion", &c.question, "");
    }
    out
}

async fn replace_member(
    tx: &mut Transaction<'_, Sqlite>,
    user_id: i64,
    d: &Dimensions,
    facts: &[Fact],
    now_ts: i64,
) -> anyhow::Result<()> {
    // Lo aprendido después (source distinta) se conserva.
    for statement in [
        "DELETE FROM member_facts WHERE user_id = ? AND source = ?",
        "DELETE FROM event_participation WHERE user_id = ? AND source = ?",
    ] {
        sqlx::query(statement)
            .bind(user_id)
            .bind(SOURCE_IMPORT)
            .execute(&mut **tx)
            .await?;
    }

    for (dimension, text, about) in facts {
        // Lo que la persona desmintió o cambió no vuelve.
        sqlx::query(
            "INSERT INTO member_facts
                (user_id, dimension, text, about, source, created_at, updated_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?6 WHERE NOT EXISTS (
                SELECT 1 FROM member_facts WHERE user_id = ?1 AND dimension = ?2 AND text = ?3
                AND status IN ('denied', 'replaced'))",
        )
        .bind(user_id)
        .bind(dimension)
        .bind(text)
        .bind(about)
        .bind(SOURCE_IMPORT)
        .bind(now_ts)
        .execute(&mut **tx)
        .await?;
    }

    for p in d.meets.iter().chain(&d.actividades) {
        let e = &p.event;
        let date = e.date.clone().unwrap_or_default();
        let key = format!("{}|{date}|{}", e.kind, normalize(&e.title).trim());
        sqlx::query(
            "INSERT INTO group_events (event_key, kind, title, date, time, place)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (event_key) DO UPDATE SET time = excluded.time, place = excluded.place",
        )
        .bind(&key)
        .bind(&e.kind)
        .bind(&e.title)
        .bind(&date)
        .bind(&e.time)
        .bind(&e.place)
        .execute(&mut **tx)
        .await?;
        // `OR IGNORE`: si la propia persona ya lo corrigió, manda su versión.
        sqlx::query(
            "INSERT OR IGNORE INTO event_participation (event_id, user_id, status, source)
             SELECT id, ?, ?, ? FROM group_events WHERE event_key = ?",
        )
        .bind(user_id)
        .bind(&p.status)
        .bind(SOURCE_IMPORT)
        .bind(&key)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn known_names(pool: &SqlitePool) -> anyhow::Result<HashMap<i64, Names>> {
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT telegram_id, name, aliases FROM member_profiles")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, aliases)| {
            let mut all: Vec<String> = serde_json::from_str(&aliases).unwrap_or_default();
            all.push(name.clone());
            all.extend(
                all.clone()
                    .iter()
                    .flat_map(|a| a.split_whitespace())
                    .map(str::to_string),
            );
            (id, Names { name, all })
        })
        .collect())
}

/// Los `<id>.json` que deja el script `perfil`, ordenados por id.
fn read_dir(dir: &Path) -> anyhow::Result<BTreeMap<i64, Dimensions>> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("no se pudo leer {}", dir.display()))?;
    let mut out = BTreeMap::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<i64>().ok())
        else {
            continue;
        };
        let raw = std::fs::read_to_string(&path)?;
        // Sin contenido en el error: solo el archivo.
        let dimensions = serde_json::from_str(&raw)
            .map_err(|_| anyhow::anyhow!("{} no tiene el formato esperado", path.display()))?;
        out.insert(id, dimensions);
    }
    Ok(out)
}

/// Carga todos los perfiles en una sola transacción. Devuelve cuántos miembros y datos.
async fn load(
    pool: &SqlitePool,
    profiles: &BTreeMap<i64, Dimensions>,
    now_ts: i64,
) -> anyhow::Result<(usize, usize)> {
    let names = known_names(pool).await?;
    let mut tx = pool.begin().await.context("Error iniciando transacción")?;
    let mut total = 0;
    for (&user_id, d) in profiles {
        let own = names.get(&user_id).cloned().unwrap_or_default();
        let others: Vec<String> = names
            .iter()
            .filter(|(id, _)| **id != user_id)
            .flat_map(|(_, n)| n.all.clone())
            .filter(|n| !own.all.contains(n))
            .collect();
        let facts = facts(d, &own, &others);
        total += facts.len();
        replace_member(&mut tx, user_id, d, &facts, now_ts).await?;
    }
    tx.commit().await.context("Error guardando los perfiles")?;
    Ok((profiles.len(), total))
}

/// Todo lo cargado, para responder.
pub async fn load_knowledge(pool: &SqlitePool) -> anyhow::Result<Knowledge> {
    // Lo propio primero: es lo que más pesa.
    let facts: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT user_id, dimension, text, about, source FROM member_facts
         WHERE status = 'active'
         ORDER BY CASE source WHEN 'self' THEN 0 WHEN 'others' THEN 1 ELSE 2 END, id",
    )
    .fetch_all(pool)
    .await
    .context("Error consultando los datos de miembros")?;
    let rows: Vec<(i64, String, String, String, i64, String)> = sqlx::query_as(
        "SELECT e.id, e.kind, e.title, e.date, p.user_id, p.status
         FROM group_events e JOIN event_participation p ON p.event_id = e.id
         ORDER BY e.date DESC, e.id",
    )
    .fetch_all(pool)
    .await
    .context("Error consultando los eventos")?;

    let mut events: Vec<(i64, KnownEvent)> = Vec::new();
    for (id, kind, title, date, user_id, status) in rows {
        if events.last().is_none_or(|(last, _)| *last != id) {
            let event = KnownEvent {
                kind,
                title,
                date,
                participants: Vec::new(),
            };
            events.push((id, event));
        }
        if let Some((_, event)) = events.last_mut() {
            event.participants.push((user_id, status));
        }
    }
    let memories: Vec<(i64, String)> =
        sqlx::query_as("SELECT user_id, text FROM profile_log ORDER BY id DESC")
            .fetch_all(pool)
            .await
            .context("Error consultando los recuerdos")?;
    Ok(Knowledge {
        memories,
        facts: facts
            .into_iter()
            .map(|(user_id, dimension, text, about, source)| KnownFact {
                imported: source == SOURCE_IMPORT,
                user_id,
                dimension,
                text,
                about,
            })
            .collect(),
        events: events.into_iter().map(|(_, e)| e).collect(),
    })
}

/// Guarda los nombres corregidos de `personas.json`.
async fn save_names(pool: &SqlitePool, path: Option<&Path>) -> anyhow::Result<usize> {
    let people = load_people(path)?;
    for (user_id, person) in &people {
        sqlx::query(
            "INSERT OR REPLACE INTO member_names (user_id, name, aliases) VALUES (?, ?, ?)",
        )
        .bind(user_id)
        .bind(&person.nombre)
        .bind(serde_json::to_string(&person.alias)?)
        .execute(pool)
        .await
        .context("Error guardando los nombres")?;
    }
    Ok(people.len())
}

/// `furry-medellin-bot load-profiles <carpeta> [personas.json]`
pub async fn run_load_profiles(
    args: &[String],
    database_url: &str,
    now_ts: i64,
) -> anyhow::Result<()> {
    const USAGE: &str = "Uso: furry-medellin-bot load-profiles <carpeta> [personas.json]";
    let (dir, people) = match args {
        [dir] => (dir, None),
        [dir, people] => (dir, Some(Path::new(people))),
        _ => bail!(USAGE),
    };
    let profiles = read_dir(Path::new(dir))?;
    if profiles.is_empty() {
        bail!("no hay perfiles <id>.json en {dir}");
    }
    let pool = crate::db::init_pool(database_url).await?;
    // Primero los nombres: la limpieza de apodos los usa.
    let named = save_names(&pool, people).await?;
    let (members, total) = load(&pool, &profiles, now_ts).await?;
    pool.close().await;
    println!("Cargados {members} perfiles con {total} datos y {named} nombres corregidos.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(species: &str) -> Dimensions {
        serde_json::from_value(serde_json::json!({
            "especie": species,
            "chistes": "Le dicen 'hola', 'briefs'.",
            "apodos": ["jajaja", "briefs"],
            "meets": [{
                "event": {"kind": "meet", "title": "Cena", "date": "2026-12-13"},
                "status": "asistió"
            }]
        }))
        .unwrap()
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn recargar_reemplaza_lo_importado_y_une_los_eventos() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        let first = BTreeMap::from([(1, profile("lobo")), (2, profile("zorro"))]);
        load(&pool, &first, 1).await.unwrap();
        sqlx::query(
            "INSERT INTO member_facts (user_id, dimension, text, source, created_at, updated_at)
             VALUES (1, 'gusto', 'el queso', 'self', 2, 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        load(&pool, &BTreeMap::from([(1, profile("venado"))]), 3)
            .await
            .unwrap();

        // Las dos personas comparten el mismo evento.
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM group_events").await, 1);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM event_participation").await,
            2
        );
        let species: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM member_facts WHERE user_id = 1 AND dimension = 'especie'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(species, ["venado"]);
        // Lo que dijo la persona sobrevive, y las muletillas no entran.
        let own = "SELECT COUNT(*) FROM member_facts WHERE source = 'self'";
        assert_eq!(count(&pool, own).await, 1);
        let junk = "SELECT COUNT(*) FROM member_facts WHERE text IN ('hola', 'jajaja')";
        assert_eq!(count(&pool, junk).await, 0);
        let found = "SELECT COUNT(*) FROM member_facts WHERE text = 'briefs'";
        assert!(count(&pool, found).await > 0);

        // Un dato desmentido no vuelve al recargar.
        sqlx::query(
            "UPDATE member_facts SET status = 'denied', source = 'self' WHERE text = 'briefs'",
        )
        .execute(&pool)
        .await
        .unwrap();
        load(&pool, &BTreeMap::from([(1, profile("venado"))]), 4)
            .await
            .unwrap();
        let back = "SELECT COUNT(*) FROM member_facts
                    WHERE user_id = 1 AND text = 'briefs' AND status = 'active'";
        assert_eq!(count(&pool, back).await, 0);
    }
}
