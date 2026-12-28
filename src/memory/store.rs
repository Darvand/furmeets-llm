//! Tablas de la memoria del grupo en SQLite y subcomando `load-memory`.

use anyhow::{bail, Context};
use sqlx::{FromRow, SqlitePool};
use std::{collections::HashMap, path::Path};

use super::reduce::MemoryFile;

/// Versión de `memory.json` que sabe cargar este binario.
const SUPPORTED_VERSION: u32 = 1;
/// Recuerdos y perfiles que vienen del importador; se reemplazan en cada carga.
const SOURCE_IMPORT: &str = "import";

pub async fn init_schema(pool: &SqlitePool) -> anyhow::Result<()> {
    const STATEMENTS: &[&str] = &[
        "CREATE TABLE IF NOT EXISTS member_profiles (
            telegram_id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            aliases TEXT NOT NULL,
            nicknames TEXT NOT NULL,
            message_count INTEGER NOT NULL,
            profile TEXT,
            source TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS memories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            detail TEXT NOT NULL,
            date TEXT NOT NULL,
            importance INTEGER NOT NULL,
            participants TEXT NOT NULL,
            mentions INTEGER NOT NULL,
            source TEXT NOT NULL
        )",
        "CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
            title, detail, tokenize = 'unicode61 remove_diacritics 2'
        )",
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        // Username de cada persona, para poder etiquetarla. El export no los trae.
        "CREATE TABLE IF NOT EXISTS usernames (
            user_id INTEGER PRIMARY KEY,
            username TEXT NOT NULL
        )",
        // Lo que Mailo aprende preguntando. Nunca pisa los perfiles importados.
        "CREATE TABLE IF NOT EXISTS learned_people (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            user_id INTEGER,
            note TEXT NOT NULL,
            taught_by INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS pending_questions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            chat_id INTEGER NOT NULL,
            bot_message_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            asked_name TEXT NOT NULL,
            name_key TEXT NOT NULL,
            candidate_user_id INTEGER,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            resolved INTEGER NOT NULL DEFAULT 0
        )",
    ];
    for statement in STATEMENTS.iter().chain(super::facts::SCHEMA) {
        sqlx::query(statement)
            .execute(pool)
            .await
            .context("Error creando las tablas de memoria")?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub telegram_id: i64,
    pub name: String,
    pub aliases: Vec<String>,
    pub nicknames: Vec<String>,
    pub profile: Option<String>,
}

#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct Memory {
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub date: String,
}

#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct Learned {
    pub name: String,
    pub user_id: Option<i64>,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionKind {
    /// "¿hablas de X?"
    Confirm,
    /// "¿quién es?"
    WhoIs,
}

impl QuestionKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::WhoIs => "who_is",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingQuestion {
    pub id: i64,
    pub kind: QuestionKind,
    pub asked_name: String,
    pub candidate_user_id: Option<i64>,
}

/// Reemplaza todo lo importado por el contenido de `file`, en una sola transacción.
pub async fn replace_imported(
    pool: &SqlitePool,
    file: &MemoryFile,
    now_ts: i64,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await.context("Error iniciando transacción")?;

    sqlx::query(
        "DELETE FROM memories_fts WHERE rowid IN (SELECT id FROM memories WHERE source = ?)",
    )
    .bind(SOURCE_IMPORT)
    .execute(&mut *tx)
    .await
    .context("Error limpiando el índice de recuerdos")?;
    sqlx::query("DELETE FROM memories WHERE source = ?")
        .bind(SOURCE_IMPORT)
        .execute(&mut *tx)
        .await
        .context("Error borrando recuerdos anteriores")?;
    sqlx::query("DELETE FROM member_profiles WHERE source = ?")
        .bind(SOURCE_IMPORT)
        .execute(&mut *tx)
        .await
        .context("Error borrando perfiles anteriores")?;

    for member in &file.members {
        sqlx::query(
            "INSERT OR REPLACE INTO member_profiles
             (telegram_id, name, aliases, nicknames, message_count, profile, source, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(member.telegram_id)
        .bind(&member.name)
        .bind(serde_json::to_string(&member.aliases)?)
        .bind(serde_json::to_string(&member.nicknames)?)
        .bind(i64::try_from(member.message_count).unwrap_or(i64::MAX))
        .bind(member.profile.as_deref())
        .bind(SOURCE_IMPORT)
        .bind(now_ts)
        .execute(&mut *tx)
        .await
        .context("Error guardando un perfil")?;
    }

    for memory in &file.memories {
        let id = sqlx::query(
            "INSERT INTO memories
             (kind, title, detail, date, importance, participants, mentions, source)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&memory.kind)
        .bind(&memory.title)
        .bind(&memory.detail)
        .bind(&memory.date)
        .bind(i64::from(memory.importance))
        .bind(serde_json::to_string(&memory.participants)?)
        .bind(i64::from(memory.mentions))
        .bind(SOURCE_IMPORT)
        .execute(&mut *tx)
        .await
        .context("Error guardando un recuerdo")?
        .last_insert_rowid();

        sqlx::query("INSERT INTO memories_fts (rowid, title, detail) VALUES (?, ?, ?)")
            .bind(id)
            .bind(&memory.title)
            .bind(&memory.detail)
            .execute(&mut *tx)
            .await
            .context("Error indexando un recuerdo")?;
    }

    sqlx::query(
        "INSERT INTO meta (key, value) VALUES ('imported_until', ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(&file.source.to)
    .execute(&mut *tx)
    .await
    .context("Error guardando metadatos")?;

    tx.commit().await.context("Error confirmando transacción")?;
    Ok(())
}

pub async fn all_profiles(pool: &SqlitePool) -> anyhow::Result<Vec<Profile>> {
    #[derive(FromRow)]
    struct Row {
        telegram_id: i64,
        name: String,
        aliases: String,
        nicknames: String,
        profile: Option<String>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT telegram_id, name, aliases, nicknames, profile
         FROM member_profiles ORDER BY message_count DESC",
    )
    .fetch_all(pool)
    .await
    .context("Error consultando perfiles")?;

    let corrections: Vec<(i64, Option<String>, String)> =
        sqlx::query_as("SELECT user_id, name, aliases FROM member_names")
            .fetch_all(pool)
            .await
            .context("Error consultando los nombres corregidos")?;
    let corrections: HashMap<i64, (Option<String>, String)> = corrections
        .into_iter()
        .map(|(id, name, aliases)| (id, (name, aliases)))
        .collect();

    Ok(rows
        .into_iter()
        .map(|r| {
            let mut name = r.name;
            let mut aliases: Vec<String> = serde_json::from_str(&r.aliases).unwrap_or_default();
            if let Some((corrected, extra)) = corrections.get(&r.telegram_id) {
                aliases.extend(serde_json::from_str::<Vec<String>>(extra).unwrap_or_default());
                if let Some(corrected) = corrected {
                    // El nombre del export se sigue reconociendo.
                    aliases.push(std::mem::replace(&mut name, corrected.clone()));
                }
            }
            Profile {
                telegram_id: r.telegram_id,
                name,
                aliases,
                nicknames: serde_json::from_str(&r.nicknames).unwrap_or_default(),
                profile: r.profile,
            }
        })
        .collect())
}

/// Guarda el `@username` actual de alguien (sin `@`); `None` si no tiene.
pub async fn set_username(
    pool: &SqlitePool,
    user_id: i64,
    username: Option<&str>,
) -> anyhow::Result<()> {
    // Un username es de una sola persona: si cambió de dueño, se le quita al anterior.
    sqlx::query("DELETE FROM usernames WHERE user_id = ? OR lower(username) = lower(?)")
        .bind(user_id)
        .bind(username)
        .execute(pool)
        .await
        .context("Error borrando el username anterior")?;
    if let Some(username) = username {
        sqlx::query("INSERT OR REPLACE INTO usernames (user_id, username) VALUES (?, ?)")
            .bind(user_id)
            .bind(username)
            .execute(pool)
            .await
            .context("Error guardando el username")?;
    }
    Ok(())
}

/// Username de cada persona conocida. Los vistos en el grupo mandan sobre los de `/fursona`.
pub async fn all_usernames(pool: &SqlitePool) -> anyhow::Result<HashMap<i64, String>> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT user_id, username FROM fursonas
         WHERE lower(username) NOT IN (SELECT lower(username) FROM usernames)
           AND user_id NOT IN (SELECT user_id FROM usernames)
         UNION ALL
         SELECT user_id, username FROM usernames",
    )
    .fetch_all(pool)
    .await
    .context("Error consultando usernames")?;
    Ok(rows.into_iter().collect())
}

/// Recuerdos que coinciden con la consulta FTS5, los más relevantes primero.
pub async fn search_memories(
    pool: &SqlitePool,
    query: &str,
    limit: i64,
) -> anyhow::Result<Vec<Memory>> {
    sqlx::query_as(
        "SELECT m.kind, m.title, m.detail, m.date
         FROM memories_fts
         JOIN memories m ON m.id = memories_fts.rowid
         WHERE memories_fts MATCH ?
         ORDER BY bm25(memories_fts), m.importance DESC, m.mentions DESC
         LIMIT ?",
    )
    .bind(query)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("Error buscando recuerdos")
}

pub async fn all_learned(pool: &SqlitePool) -> anyhow::Result<Vec<Learned>> {
    sqlx::query_as(
        "SELECT name, user_id, note FROM learned_people ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(pool)
    .await
    .context("Error consultando lo aprendido")
}

pub async fn add_learned(
    pool: &SqlitePool,
    name: &str,
    user_id: Option<i64>,
    note: &str,
    taught_by: i64,
    now_ts: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO learned_people (name, user_id, note, taught_by, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(name)
    .bind(user_id)
    .bind(note)
    .bind(taught_by)
    .bind(now_ts)
    .execute(pool)
    .await
    .context("Error guardando lo aprendido")?;
    Ok(())
}

pub async fn count_learned_since(pool: &SqlitePool, since_ts: i64) -> anyhow::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM learned_people WHERE created_at >= ?")
        .bind(since_ts)
        .fetch_one(pool)
        .await
        .context("Error contando enseñanzas")
}

/// `true` si no se puede preguntar ahora: ya hay una pregunta abierta en el chat o ya se
/// preguntó por ese nombre después de `since_ts`.
pub async fn question_blocked(
    pool: &SqlitePool,
    chat_id: i64,
    name_key: &str,
    since_ts: i64,
    now_ts: i64,
) -> anyhow::Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pending_questions
         WHERE chat_id = ? AND ((resolved = 0 AND expires_at > ?)
             OR (name_key = ? AND created_at >= ?))",
    )
    .bind(chat_id)
    .bind(now_ts)
    .bind(name_key)
    .bind(since_ts)
    .fetch_one(pool)
    .await
    .context("Error consultando preguntas pendientes")?;
    Ok(count > 0)
}

#[allow(clippy::too_many_arguments)]
pub async fn add_question(
    pool: &SqlitePool,
    chat_id: i64,
    bot_message_id: i64,
    kind: QuestionKind,
    asked_name: &str,
    name_key: &str,
    candidate_user_id: Option<i64>,
    now_ts: i64,
    expires_at: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO pending_questions
         (chat_id, bot_message_id, kind, asked_name, name_key, candidate_user_id, created_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(chat_id)
    .bind(bot_message_id)
    .bind(kind.as_str())
    .bind(asked_name)
    .bind(name_key)
    .bind(candidate_user_id)
    .bind(now_ts)
    .bind(expires_at)
    .execute(pool)
    .await
    .context("Error guardando la pregunta pendiente")?;
    Ok(())
}

/// La pregunta abierta que corresponde a un mensaje de Mailo, si no ha caducado.
pub async fn find_question(
    pool: &SqlitePool,
    chat_id: i64,
    bot_message_id: i64,
    now_ts: i64,
) -> anyhow::Result<Option<PendingQuestion>> {
    let row: Option<(i64, String, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, kind, asked_name, candidate_user_id FROM pending_questions
         WHERE chat_id = ? AND bot_message_id = ? AND resolved = 0 AND expires_at > ?",
    )
    .bind(chat_id)
    .bind(bot_message_id)
    .bind(now_ts)
    .fetch_optional(pool)
    .await
    .context("Error consultando la pregunta pendiente")?;

    Ok(row.map(
        |(id, kind, asked_name, candidate_user_id)| PendingQuestion {
            id,
            kind: if kind == "confirm" {
                QuestionKind::Confirm
            } else {
                QuestionKind::WhoIs
            },
            asked_name,
            candidate_user_id,
        },
    ))
}

pub async fn resolve_question(pool: &SqlitePool, id: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE pending_questions SET resolved = 1 WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .context("Error cerrando la pregunta pendiente")?;
    Ok(())
}

/// Lee y valida un `memory.json`.
fn read_memory_file(path: &Path) -> anyhow::Result<MemoryFile> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("No se pudo leer {}", path.display()))?;
    // El error de serde no se propaga: puede citar contenido del archivo en los logs.
    let Ok(file) = serde_json::from_str::<MemoryFile>(&raw) else {
        bail!("{} no tiene el formato de memory.json", path.display());
    };
    if file.version != SUPPORTED_VERSION {
        bail!("Versión de memory.json no soportada: {}", file.version);
    }
    if file.members.is_empty() && file.memories.is_empty() {
        bail!("memory.json está vacío; no se borra lo que ya estaba cargado");
    }
    Ok(file)
}

/// `furry-medellin-bot load-memory <memory.json> [--delete-after]`
pub async fn run_load_memory(
    args: &[String],
    database_url: &str,
    now_ts: i64,
) -> anyhow::Result<()> {
    const USAGE: &str = "Uso: furry-medellin-bot load-memory <memory.json> [--delete-after]";
    let mut path = None;
    let mut delete_after = false;
    for arg in args {
        match arg.as_str() {
            "--delete-after" => delete_after = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if !other.starts_with('-') && path.is_none() => path = Some(Path::new(other)),
            other => bail!("Argumento no reconocido: {other}. {USAGE}"),
        }
    }
    let Some(path) = path else { bail!(USAGE) };

    let file = read_memory_file(path)?;
    let pool = crate::db::init_pool(database_url).await?;
    replace_imported(&pool, &file, now_ts).await?;
    pool.close().await;

    println!(
        "Cargados {} miembros y {} recuerdos.",
        file.members.len(),
        file.memories.len()
    );
    if delete_after {
        std::fs::remove_file(path)
            .with_context(|| format!("Cargado, pero no se pudo borrar {}", path.display()))?;
        println!("Borrado {}.", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::reduce::{MemberOut, MemoryOut, SourceInfo};

    fn file(title: &str) -> MemoryFile {
        MemoryFile {
            version: 1,
            generated_at: "2026-12-01".into(),
            source: SourceInfo {
                months: 6,
                from: "2026-06-01".into(),
                to: "2026-12-01".into(),
                messages: 1,
                chunks: 1,
                model: "m".into(),
            },
            members: vec![MemberOut {
                telegram_id: 7,
                name: "Lobito".into(),
                aliases: vec!["Lobi".into()],
                nicknames: vec![],
                message_count: 10,
                profile: Some("Dibuja mucho".into()),
            }],
            memories: vec![MemoryOut {
                kind: "meet".into(),
                title: title.into(),
                detail: "Fueron al parque a tomar café".into(),
                date: "2026-10-01".into(),
                importance: 4,
                participants: vec![7],
                mentions: 1,
            }],
        }
    }

    #[tokio::test]
    async fn carga_reemplaza_y_busca_sin_tildes() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        replace_imported(&pool, &file("Meet de octubre"), 1)
            .await
            .unwrap();
        add_learned(&pool, "Lobis", Some(7), "", 1, 1)
            .await
            .unwrap();
        replace_imported(&pool, &file("Meet de Halloween"), 2)
            .await
            .unwrap();

        let found = search_memories(&pool, "\"cafe\"", 5).await.unwrap();
        assert_eq!(found.len(), 1, "la carga anterior debe quedar reemplazada");
        assert_eq!(found[0].title, "Meet de Halloween");
        assert_eq!(all_profiles(&pool).await.unwrap()[0].aliases, vec!["Lobi"]);
        // Lo aprendido sobrevive a una nueva carga.
        assert_eq!(all_learned(&pool).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn usernames_se_actualizan_y_no_se_duplican() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        crate::db::upsert_fursona(&pool, 1, "de_fursona", "zorro", None, 1)
            .await
            .unwrap();
        assert_eq!(all_usernames(&pool).await.unwrap()[&1], "de_fursona");

        set_username(&pool, 1, Some("Nuevo_User")).await.unwrap();
        assert_eq!(all_usernames(&pool).await.unwrap()[&1], "Nuevo_User");

        set_username(&pool, 2, Some("nuevo_user")).await.unwrap();
        let users = all_usernames(&pool).await.unwrap();
        assert_eq!(users[&2], "nuevo_user");
        assert_eq!(users[&1], "de_fursona");

        set_username(&pool, 2, None).await.unwrap();
        assert!(!all_usernames(&pool).await.unwrap().contains_key(&2));
    }

    #[tokio::test]
    async fn preguntas_caducan_y_no_se_repiten() {
        let pool = crate::db::init_pool("sqlite::memory:").await.unwrap();
        add_question(
            &pool,
            1,
            50,
            QuestionKind::WhoIs,
            "Pepe",
            "pepe",
            None,
            100,
            200,
        )
        .await
        .unwrap();

        assert!(find_question(&pool, 1, 50, 150).await.unwrap().is_some());
        assert!(find_question(&pool, 1, 50, 200).await.unwrap().is_none());
        assert!(find_question(&pool, 2, 50, 150).await.unwrap().is_none());
        // Abierta: bloquea cualquier nombre. Caducada: bloquea solo el mismo nombre.
        assert!(question_blocked(&pool, 1, "otro", 0, 150).await.unwrap());
        assert!(!question_blocked(&pool, 1, "otro", 0, 300).await.unwrap());
        assert!(question_blocked(&pool, 1, "pepe", 0, 300).await.unwrap());
        assert!(!question_blocked(&pool, 1, "pepe", 101, 300).await.unwrap());
    }

    #[test]
    fn rechaza_archivos_vacios_o_de_otra_version() {
        let dir = std::env::temp_dir().join(format!("memoria-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.json");

        let mut bad = file("x");
        bad.version = 2;
        std::fs::write(&path, serde_json::to_string(&bad).unwrap()).unwrap();
        assert!(read_memory_file(&path).is_err());

        bad.version = 1;
        bad.members.clear();
        bad.memories.clear();
        std::fs::write(&path, serde_json::to_string(&bad).unwrap()).unwrap();
        assert!(read_memory_file(&path).is_err());

        std::fs::write(&path, serde_json::to_string(&file("x")).unwrap()).unwrap();
        assert!(read_memory_file(&path).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
