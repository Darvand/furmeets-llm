use anyhow::Context;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    FromRow, SqlitePool,
};
use std::str::FromStr;

#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct MemberStat {
    pub user_id: i64,
    pub display_name: String,
    pub message_count: i64,
    pub last_seen: i64,
}

#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: i64,
    pub chat_id: i64,
    pub user_id: i64,
    pub display_name: String,
    pub content: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct EventRecord {
    pub id: i64,
    pub chat_id: i64,
    pub description: String,
    pub created_by: String,
    pub created_at: i64,
}

/// Fursona registrada por su propio dueño desde el chat privado con el bot.
#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct Fursona {
    pub user_id: i64,
    /// Username de Telegram en minúsculas, tal como estaba al registrarse.
    pub username: String,
    pub description: String,
    /// Descripción traducida/condensada al inglés para el generador de imágenes.
    pub description_en: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityReport {
    pub top_active: Vec<MemberStat>,
    pub ghosts: Vec<MemberStat>,
}

/// Inicializa el pool de SQLite con modo WAL, timeout de espera y esquema base.
pub async fn init_pool(database_url: &str) -> anyhow::Result<SqlitePool> {
    let is_memory = database_url.contains(":memory:");

    let mut connect_opts = SqliteConnectOptions::from_str(database_url)
        .with_context(|| format!("URL de SQLite inválida: {database_url}"))?
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::from_secs(5));

    if !is_memory {
        connect_opts = connect_opts.journal_mode(SqliteJournalMode::Wal);
    }

    let pool = SqlitePoolOptions::new()
        .max_connections(if is_memory { 1 } else { 5 })
        .connect_with(connect_opts)
        .await
        .context("No se pudo conectar a SQLite")?;

    init_schema(&pool).await?;
    Ok(pool)
}

/// Crea las tablas e índices requeridos si no existen.
pub async fn init_schema(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS members (
            chat_id INTEGER NOT NULL,
            user_id INTEGER NOT NULL,
            display_name TEXT NOT NULL,
            message_count INTEGER NOT NULL DEFAULT 0,
            last_seen INTEGER NOT NULL,
            PRIMARY KEY (chat_id, user_id)
        );
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando tabla members")?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            chat_id INTEGER NOT NULL,
            user_id INTEGER NOT NULL,
            display_name TEXT NOT NULL,
            content TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando tabla messages")?;

    sqlx::query(
        r#"
        CREATE INDEX IF NOT EXISTS idx_messages_chat_created
            ON messages (chat_id, created_at DESC, id DESC);
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando índice de messages")?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            chat_id INTEGER NOT NULL,
            description TEXT NOT NULL,
            created_by TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando tabla events")?;

    sqlx::query(
        r#"
        CREATE INDEX IF NOT EXISTS idx_events_chat_created
            ON events (chat_id, created_at DESC, id DESC);
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando índice de events")?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS fursonas (
            user_id INTEGER PRIMARY KEY,
            username TEXT NOT NULL,
            description TEXT NOT NULL,
            description_en TEXT,
            updated_at INTEGER NOT NULL
        );
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando tabla fursonas")?;

    sqlx::query(
        r#"
        CREATE UNIQUE INDEX IF NOT EXISTS idx_fursonas_username
            ON fursonas (username);
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando índice de fursonas")?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS stolen_stickers (
            chat_id INTEGER NOT NULL,
            file_unique_id TEXT NOT NULL,
            file_id TEXT NOT NULL,
            emoji TEXT,
            stolen_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            PRIMARY KEY (chat_id, file_unique_id)
        );
        "#,
    )
    .execute(pool)
    .await
    .context("Error creando tabla stolen_stickers")?;

    crate::memory::store::init_schema(pool).await?;

    Ok(())
}

/// Crea o reemplaza la fursona de `user_id`. `username` debe venir en minúsculas.
/// Si otro usuario tenía registrado ese mismo username (p. ej. lo cambió), se le quita
/// para mantener el username único.
pub async fn upsert_fursona(
    pool: &SqlitePool,
    user_id: i64,
    username: &str,
    description: &str,
    description_en: Option<&str>,
    timestamp: i64,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await.context("Error iniciando transacción")?;

    sqlx::query("DELETE FROM fursonas WHERE username = ? AND user_id != ?;")
        .bind(username)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .context("Error liberando username de fursona")?;

    sqlx::query(
        r#"
        INSERT INTO fursonas (user_id, username, description, description_en, updated_at)
        VALUES (?, ?, ?, ?, ?)
        ON CONFLICT(user_id) DO UPDATE SET
            username = excluded.username,
            description = excluded.description,
            description_en = excluded.description_en,
            updated_at = excluded.updated_at;
        "#,
    )
    .bind(user_id)
    .bind(username)
    .bind(description)
    .bind(description_en)
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .context("Error guardando fursona")?;

    tx.commit().await.context("Error confirmando transacción")?;
    Ok(())
}

/// Busca la fursona de un usuario por su id de Telegram.
pub async fn get_fursona_by_user(
    pool: &SqlitePool,
    user_id: i64,
) -> anyhow::Result<Option<Fursona>> {
    sqlx::query_as(
        r#"
        SELECT user_id, username, description, description_en, updated_at
        FROM fursonas
        WHERE user_id = ?;
        "#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .context("Error consultando fursona por usuario")
}

/// Busca una fursona por username (sin `@`, sin distinguir mayúsculas).
pub async fn get_fursona_by_username(
    pool: &SqlitePool,
    username: &str,
) -> anyhow::Result<Option<Fursona>> {
    sqlx::query_as(
        r#"
        SELECT user_id, username, description, description_en, updated_at
        FROM fursonas
        WHERE username = ?;
        "#,
    )
    .bind(username.to_ascii_lowercase())
    .fetch_optional(pool)
    .await
    .context("Error consultando fursona por username")
}

/// Elimina la fursona de un usuario. Retorna `true` si existía.
pub async fn delete_fursona(pool: &SqlitePool, user_id: i64) -> anyhow::Result<bool> {
    let result = sqlx::query("DELETE FROM fursonas WHERE user_id = ?;")
        .bind(user_id)
        .execute(pool)
        .await
        .context("Error eliminando fursona")?;

    Ok(result.rows_affected() > 0)
}

/// Registra un mensaje de usuario real y actualiza su contador de actividad en una transacción.
pub async fn record_message(
    pool: &SqlitePool,
    chat_id: i64,
    user_id: i64,
    display_name: &str,
    content: &str,
    timestamp: i64,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await.context("Error iniciando transacción")?;

    sqlx::query(
        r#"
        INSERT INTO members (chat_id, user_id, display_name, message_count, last_seen)
        VALUES (?, ?, ?, 1, ?)
        ON CONFLICT(chat_id, user_id) DO UPDATE SET
            display_name = excluded.display_name,
            message_count = members.message_count + 1,
            last_seen = MAX(members.last_seen, excluded.last_seen);
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .bind(display_name)
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .context("Error actualizando miembro")?;

    sqlx::query(
        r#"
        INSERT INTO messages (chat_id, user_id, display_name, content, created_at)
        VALUES (?, ?, ?, ?, ?);
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .bind(display_name)
    .bind(content)
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .context("Error guardando mensaje")?;

    tx.commit().await.context("Error confirmando transacción")?;
    Ok(())
}

/// Guarda un mensaje enviado por el propio bot en el historial. A diferencia de
/// `record_message`, **no toca `members`**, para que el bot no aparezca en `/actividad`.
pub async fn record_bot_message(
    pool: &SqlitePool,
    chat_id: i64,
    bot_id: i64,
    display_name: &str,
    content: &str,
    timestamp: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        INSERT INTO messages (chat_id, user_id, display_name, content, created_at)
        VALUES (?, ?, ?, ?, ?);
        "#,
    )
    .bind(chat_id)
    .bind(bot_id)
    .bind(display_name)
    .bind(content)
    .bind(timestamp)
    .execute(pool)
    .await
    .context("Error guardando mensaje del bot")?;

    Ok(())
}

/// Mensajes del bot que contienen `needle` (sin distinguir mayúsculas), del más reciente al más viejo.
pub async fn get_bot_messages_containing(
    pool: &SqlitePool,
    chat_id: i64,
    bot_id: i64,
    needle: &str,
    limit: i64,
) -> anyhow::Result<Vec<String>> {
    sqlx::query_scalar(
        r#"
        SELECT content
        FROM messages
        WHERE chat_id = ? AND user_id = ? AND instr(lower(content), ?) > 0
        ORDER BY created_at DESC, id DESC
        LIMIT ?;
        "#,
    )
    .bind(chat_id)
    .bind(bot_id)
    .bind(needle.to_lowercase())
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("Error consultando mensajes del bot")
}

/// Recupera los últimos `limit` mensajes del chat ordenados cronológicamente (del más viejo al más nuevo).
pub async fn get_recent_messages(
    pool: &SqlitePool,
    chat_id: i64,
    limit: i64,
) -> anyhow::Result<Vec<StoredMessage>> {
    let mut rows: Vec<StoredMessage> = sqlx::query_as(
        r#"
        SELECT id, chat_id, user_id, display_name, content, created_at
        FROM messages
        WHERE chat_id = ?
        ORDER BY created_at DESC, id DESC
        LIMIT ?;
        "#,
    )
    .bind(chat_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("Error consultando mensajes recientes")?;

    rows.reverse();
    Ok(rows)
}

/// Obtiene el Top N más activos y el Top N con menos mensajes (> 0).
pub async fn get_activity_report(
    pool: &SqlitePool,
    chat_id: i64,
    limit: i64,
) -> anyhow::Result<ActivityReport> {
    let top_active: Vec<MemberStat> = sqlx::query_as(
        r#"
        SELECT user_id, display_name, message_count, last_seen
        FROM members
        WHERE chat_id = ? AND message_count > 0
        ORDER BY message_count DESC, last_seen DESC
        LIMIT ?;
        "#,
    )
    .bind(chat_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("Error consultando top activos")?;

    let ghosts: Vec<MemberStat> = sqlx::query_as(
        r#"
        SELECT user_id, display_name, message_count, last_seen
        FROM members
        WHERE chat_id = ? AND message_count > 0
        ORDER BY message_count ASC, last_seen ASC
        LIMIT ?;
        "#,
    )
    .bind(chat_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .context("Error consultando fantasmas")?;

    Ok(ActivityReport { top_active, ghosts })
}

/// Guarda un nuevo evento / meet en SQLite y retorna el registro creado.
pub async fn create_event(
    pool: &SqlitePool,
    chat_id: i64,
    description: &str,
    created_by: &str,
    timestamp: i64,
) -> anyhow::Result<EventRecord> {
    let event: EventRecord = sqlx::query_as(
        r#"
        INSERT INTO events (chat_id, description, created_by, created_at)
        VALUES (?, ?, ?, ?)
        RETURNING id, chat_id, description, created_by, created_at;
        "#,
    )
    .bind(chat_id)
    .bind(description)
    .bind(created_by)
    .bind(timestamp)
    .fetch_one(pool)
    .await
    .context("Error guardando evento")?;

    Ok(event)
}

/// Obtiene el último evento registrado para un chat.
pub async fn get_latest_event(
    pool: &SqlitePool,
    chat_id: i64,
) -> anyhow::Result<Option<EventRecord>> {
    let event: Option<EventRecord> = sqlx::query_as(
        r#"
        SELECT id, chat_id, description, created_by, created_at
        FROM events
        WHERE chat_id = ?
        ORDER BY created_at DESC, id DESC
        LIMIT 1;
        "#,
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await
    .context("Error consultando último evento")?;

    Ok(event)
}

/// Elimina mensajes con antigüedad mayor a `older_than_days` días respecto a `now_ts`.
pub async fn cleanup_old_messages(
    pool: &SqlitePool,
    older_than_days: i64,
    now_ts: i64,
) -> anyhow::Result<u64> {
    let cutoff_ts = now_ts - older_than_days.saturating_mul(86_400);

    let result = sqlx::query("DELETE FROM messages WHERE created_at < ?;")
        .bind(cutoff_ts)
        .execute(pool)
        .await
        .context("Error limpiando mensajes antiguos")?;

    Ok(result.rows_affected())
}

/// Sticker que Mailo tiene robado y todavía puede usar.
#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct StolenSticker {
    pub file_id: String,
    pub emoji: Option<String>,
}

/// Lo necesario para decidir si se puede robar un sticker en un chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StickerStash {
    /// Stickers vigentes.
    pub active: i64,
    /// Cuándo fue el último robo que se conserva.
    pub last_stolen_at: Option<i64>,
    /// El sticker que se quiere robar ya está en la colección.
    pub already_owned: bool,
}

pub async fn get_sticker_stash(
    pool: &SqlitePool,
    chat_id: i64,
    file_unique_id: &str,
    now_ts: i64,
) -> anyhow::Result<StickerStash> {
    let (active, last_stolen_at, owned): (i64, Option<i64>, i64) = sqlx::query_as(
        r#"
        SELECT
            COUNT(CASE WHEN expires_at > ?1 THEN 1 END),
            MAX(stolen_at),
            COUNT(CASE WHEN expires_at > ?1 AND file_unique_id = ?2 THEN 1 END)
        FROM stolen_stickers
        WHERE chat_id = ?3;
        "#,
    )
    .bind(now_ts)
    .bind(file_unique_id)
    .bind(chat_id)
    .fetch_one(pool)
    .await
    .context("Error consultando los stickers robados")?;

    Ok(StickerStash {
        active,
        last_stolen_at,
        already_owned: owned > 0,
    })
}

pub async fn save_stolen_sticker(
    pool: &SqlitePool,
    chat_id: i64,
    file_unique_id: &str,
    file_id: &str,
    emoji: Option<&str>,
    stolen_at: i64,
    expires_at: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        INSERT INTO stolen_stickers
            (chat_id, file_unique_id, file_id, emoji, stolen_at, expires_at)
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(chat_id, file_unique_id) DO UPDATE SET
            file_id = excluded.file_id,
            emoji = excluded.emoji,
            stolen_at = excluded.stolen_at,
            expires_at = excluded.expires_at;
        "#,
    )
    .bind(chat_id)
    .bind(file_unique_id)
    .bind(file_id)
    .bind(emoji)
    .bind(stolen_at)
    .bind(expires_at)
    .execute(pool)
    .await
    .context("Error guardando el sticker robado")?;
    Ok(())
}

/// Un sticker vigente del chat, elegido al azar.
pub async fn random_stolen_sticker(
    pool: &SqlitePool,
    chat_id: i64,
    now_ts: i64,
) -> anyhow::Result<Option<StolenSticker>> {
    sqlx::query_as(
        r#"
        SELECT file_id, emoji
        FROM stolen_stickers
        WHERE chat_id = ? AND expires_at > ?
        ORDER BY RANDOM()
        LIMIT 1;
        "#,
    )
    .bind(chat_id)
    .bind(now_ts)
    .fetch_optional(pool)
    .await
    .context("Error eligiendo un sticker robado")
}

pub async fn delete_expired_stickers(pool: &SqlitePool, now_ts: i64) -> anyhow::Result<u64> {
    let result = sqlx::query("DELETE FROM stolen_stickers WHERE expires_at <= ?;")
        .bind(now_ts)
        .execute(pool)
        .await
        .context("Error borrando stickers caducados")?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_stolen_stickers_expire_and_stay_unique() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");
        let empty = get_sticker_stash(&pool, 1, "a", 0).await.unwrap();
        assert_eq!(empty.active, 0);
        assert_eq!(empty.last_stolen_at, None);
        assert!(!empty.already_owned);

        save_stolen_sticker(&pool, 1, "a", "file-a", Some("x"), 100, 200)
            .await
            .unwrap();
        save_stolen_sticker(&pool, 1, "a", "file-a2", None, 110, 200)
            .await
            .unwrap();
        save_stolen_sticker(&pool, 1, "b", "file-b", None, 120, 500)
            .await
            .unwrap();
        save_stolen_sticker(&pool, 2, "c", "file-c", None, 900, 999)
            .await
            .unwrap();

        let stash = get_sticker_stash(&pool, 1, "a", 150).await.unwrap();
        assert_eq!(stash.active, 2, "el duplicado no suma");
        assert_eq!(stash.last_stolen_at, Some(120));
        assert!(stash.already_owned);

        // "a" caducado: ya no cuenta ni se elige.
        let later = get_sticker_stash(&pool, 1, "a", 300).await.unwrap();
        assert_eq!(later.active, 1);
        assert!(!later.already_owned);
        for _ in 0..10 {
            let picked = random_stolen_sticker(&pool, 1, 300).await.unwrap().unwrap();
            assert_eq!(picked.file_id, "file-b");
        }
        assert!(random_stolen_sticker(&pool, 1, 500)
            .await
            .unwrap()
            .is_none());

        assert_eq!(delete_expired_stickers(&pool, 300).await.unwrap(), 1);
        pool.close().await;
    }

    #[tokio::test]
    async fn test_fursona_upsert_lookup_and_delete() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");

        upsert_fursona(
            &pool,
            1,
            "zorro_fan",
            "zorro naranja",
            Some("orange fox"),
            100,
        )
        .await
        .unwrap();

        let by_name = get_fursona_by_username(&pool, "Zorro_Fan")
            .await
            .unwrap()
            .expect("debe encontrarla sin distinguir mayúsculas");
        assert_eq!(by_name.user_id, 1);
        assert_eq!(by_name.description_en.as_deref(), Some("orange fox"));

        // Reemplaza la descripción del mismo usuario
        upsert_fursona(&pool, 1, "zorro_fan", "lobo gris", None, 200)
            .await
            .unwrap();
        let by_user = get_fursona_by_user(&pool, 1).await.unwrap().unwrap();
        assert_eq!(by_user.description, "lobo gris");
        assert_eq!(by_user.description_en, None);
        assert_eq!(by_user.updated_at, 200);

        assert!(get_fursona_by_username(&pool, "otro_user")
            .await
            .unwrap()
            .is_none());

        assert!(delete_fursona(&pool, 1).await.unwrap());
        assert!(!delete_fursona(&pool, 1).await.unwrap());
        assert!(get_fursona_by_user(&pool, 1).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_fursona_username_change_requires_reregistering() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");

        upsert_fursona(&pool, 1, "viejo_user", "zorro", None, 100)
            .await
            .unwrap();
        // El username viejo sigue apuntando al usuario hasta que se vuelva a registrar
        assert!(get_fursona_by_username(&pool, "nuevo_user")
            .await
            .unwrap()
            .is_none());

        upsert_fursona(&pool, 1, "nuevo_user", "zorro", None, 200)
            .await
            .unwrap();
        assert!(get_fursona_by_username(&pool, "viejo_user")
            .await
            .unwrap()
            .is_none());
        assert!(get_fursona_by_username(&pool, "nuevo_user")
            .await
            .unwrap()
            .is_some());

        // Otro usuario toma el username: se lo quita al anterior dueño
        upsert_fursona(&pool, 2, "nuevo_user", "lobo", None, 300)
            .await
            .unwrap();
        assert!(get_fursona_by_user(&pool, 1).await.unwrap().is_none());
        assert_eq!(
            get_fursona_by_username(&pool, "nuevo_user")
                .await
                .unwrap()
                .unwrap()
                .user_id,
            2
        );
    }

    #[tokio::test]
    async fn test_tables_and_message_count_increment() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");

        record_message(&pool, -1001, 1, "Lobo Paisa", "Qué más pues", 1_000)
            .await
            .unwrap();
        record_message(&pool, -1001, 1, "Lobo Paisa Updated", "Todo bien", 1_010)
            .await
            .unwrap();
        record_message(&pool, -1001, 2, "Zorro Café", "Buenas", 1_020)
            .await
            .unwrap();
        // Otro chat distinto no debe mezclarse
        record_message(&pool, -9999, 3, "Otro Chat", "Hola", 1_030)
            .await
            .unwrap();

        let report = get_activity_report(&pool, -1001, 5).await.unwrap();
        assert_eq!(report.top_active.len(), 2);
        assert_eq!(report.top_active[0].user_id, 1);
        assert_eq!(report.top_active[0].display_name, "Lobo Paisa Updated");
        assert_eq!(report.top_active[0].message_count, 2);
        assert_eq!(report.top_active[0].last_seen, 1_010);

        assert_eq!(report.ghosts.len(), 2);
        assert_eq!(report.ghosts[0].user_id, 2);
        assert_eq!(report.ghosts[0].message_count, 1);

        let recent = get_recent_messages(&pool, -1001, 10).await.unwrap();
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[0].content, "Qué más pues");
        assert_eq!(recent[1].content, "Todo bien");
        assert_eq!(recent[2].content, "Buenas");

        pool.close().await;
    }

    #[tokio::test]
    async fn test_bot_messages_do_not_touch_members() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");
        let bot_id = 999;

        record_message(&pool, -1001, 1, "Lobo", "por que no vas a las meets", 1_000)
            .await
            .unwrap();
        record_bot_message(&pool, -1001, bot_id, "Mailo", "mi mama no me deja", 1_001)
            .await
            .unwrap();
        record_bot_message(
            &pool,
            -1001,
            bot_id,
            "Mailo",
            "tengo que ver mi serie",
            1_002,
        )
        .await
        .unwrap();
        record_bot_message(
            &pool,
            -1001,
            bot_id,
            "Mailo",
            "las MEETS me dan sueno",
            1_003,
        )
        .await
        .unwrap();
        record_bot_message(&pool, -9999, bot_id, "Mailo", "meet en otro chat", 1_004)
            .await
            .unwrap();

        // El bot no aparece en la actividad
        let report = get_activity_report(&pool, -1001, 5).await.unwrap();
        assert_eq!(report.top_active.len(), 1);
        assert_eq!(report.top_active[0].user_id, 1);

        // Pero sí en el historial
        let recent = get_recent_messages(&pool, -1001, 10).await.unwrap();
        assert_eq!(recent.len(), 4);
        assert_eq!(recent[1].user_id, bot_id);
        assert_eq!(recent[1].display_name, "Mailo");

        // Solo sus propios mensajes sobre meets, del más nuevo al más viejo y de ese chat
        let about_meets = get_bot_messages_containing(&pool, -1001, bot_id, "meet", 5)
            .await
            .unwrap();
        assert_eq!(about_meets, vec!["las MEETS me dan sueno".to_string()]);

        let limited = get_bot_messages_containing(&pool, -1001, bot_id, "mi", 1)
            .await
            .unwrap();
        assert_eq!(limited.len(), 1);

        pool.close().await;
    }

    #[tokio::test]
    async fn test_create_and_get_latest_event() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");

        assert!(get_latest_event(&pool, -1001).await.unwrap().is_none());

        let first = create_event(
            &pool,
            -1001,
            "Meet sábado en Parque del Poblado",
            "Lobo Paisa",
            1_000,
        )
        .await
        .unwrap();
        assert_eq!(first.description, "Meet sábado en Parque del Poblado");

        let second = create_event(
            &pool,
            -1001,
            "Meet domingo en Ciudad del Río 3pm",
            "Zorro Café",
            2_000,
        )
        .await
        .unwrap();

        let latest = get_latest_event(&pool, -1001)
            .await
            .unwrap()
            .expect("debe existir un evento");
        assert_eq!(latest.id, second.id);
        assert_eq!(latest.description, "Meet domingo en Ciudad del Río 3pm");
        assert_eq!(latest.created_by, "Zorro Café");

        pool.close().await;
    }

    #[tokio::test]
    async fn test_cleanup_old_messages() {
        let pool = init_pool("sqlite::memory:").await.expect("pool en memoria");
        let now = 10_000_000_i64;
        let day = 86_400_i64;

        record_message(&pool, -1001, 1, "User", "muy viejo", now - 8 * day)
            .await
            .unwrap();
        record_message(&pool, -1001, 1, "User", "justo pasado", now - 7 * day - 1)
            .await
            .unwrap();
        record_message(&pool, -1001, 1, "User", "reciente 1", now - 6 * day)
            .await
            .unwrap();
        record_message(&pool, -1001, 1, "User", "reciente 2", now)
            .await
            .unwrap();

        let deleted = cleanup_old_messages(&pool, 7, now).await.unwrap();
        assert_eq!(deleted, 2);

        let remaining = get_recent_messages(&pool, -1001, 10).await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].content, "reciente 1");
        assert_eq!(remaining[1].content, "reciente 2");

        pool.close().await;
    }
}
