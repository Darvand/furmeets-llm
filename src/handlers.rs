use crate::{
    db::{self, EventRecord, StoredMessage},
    llm::LlmClient,
};
use chrono::Utc;
use rand::Rng;
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    fmt::Write as _,
    sync::Arc,
    time::{Duration, Instant},
};
use teloxide::{
    prelude::*,
    sugar::request::RequestReplyExt,
    types::{InputFile, User},
    utils::command::BotCommands,
};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

const SPONTANEOUS_PROBABILITY: f64 = 0.45;
const DIRECT_CONTEXT_LIMIT: i64 = 12;
const SPONTANEOUS_CONTEXT_LIMIT: i64 = 18;
const SUMMARY_HISTORY_LIMIT: i64 = 1000;
const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4000;
const TELEGRAM_MAX_CAPTION_CHARS: usize = 1000;
const MAX_DRAW_PROMPT_CHARS: usize = 500;
const MAX_MEET_DESC_CHARS: usize = 1000;
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

mod command_def {
    #![allow(unreachable_code)]
    use teloxide::utils::command::BotCommands;

    #[derive(BotCommands, Clone, Debug)]
    #[command(
        rename_rule = "lowercase",
        description = "Comandos de la comunidad Furry Medellín:"
    )]
    pub enum Command {
        #[command(description = "Muestra los comandos disponibles.")]
        Help,
        #[command(description = "Resume los últimos mensajes del grupo con Gemini Flash.")]
        Resumen,
        #[command(description = "Muestra el Top 5 de parlanchines y Top 5 de fantasmas.")]
        Actividad,
        #[command(description = "Muestra la próxima meet o evento registrado.")]
        Meet,
        #[command(description = "Registra un nuevo evento: /setmeet <descripción>")]
        Setmeet(String),
        #[command(description = "Genera una imagen gratuita: /dibujar <prompt>")]
        Dibujar(String),
    }
}

pub use command_def::Command;

/// Controlador de cooldown global anti-spam para proteger cuotas gratuitas.
pub struct CooldownGate {
    last_call: Mutex<Option<Instant>>,
    cooldown: Duration,
}

impl CooldownGate {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            last_call: Mutex::new(None),
            cooldown,
        }
    }

    pub async fn try_acquire(&self) -> bool {
        self.try_acquire_at(Instant::now()).await
    }

    pub async fn try_acquire_at(&self, now: Instant) -> bool {
        let mut guard = self.last_call.lock().await;
        if self.cooldown.is_zero() {
            *guard = Some(now);
            return true;
        }

        match *guard {
            None => {
                *guard = Some(now);
                true
            }
            Some(prev) => {
                if now.saturating_duration_since(prev) >= self.cooldown {
                    *guard = Some(now);
                    true
                } else {
                    false
                }
            }
        }
    }
}

pub struct AppState {
    pub db: SqlitePool,
    pub llm: LlmClient,
    pub http: reqwest::Client,
    pub bot_id: UserId,
    pub bot_username: String,
    pub spontaneous_every_n: usize,
    pub chat_counters: Mutex<HashMap<i64, usize>>,
    pub cooldown: CooldownGate,
}

impl AppState {
    pub fn new(
        db: SqlitePool,
        llm: LlmClient,
        http: reqwest::Client,
        bot_id: UserId,
        bot_username: String,
        spontaneous_every_n: usize,
        cooldown_seconds: u64,
    ) -> Self {
        Self {
            db,
            llm,
            http,
            bot_id,
            bot_username,
            spontaneous_every_n,
            chat_counters: Mutex::new(HashMap::new()),
            cooldown: CooldownGate::new(Duration::from_secs(cooldown_seconds)),
        }
    }

    pub async fn next_chat_message_count(&self, chat_id: i64) -> usize {
        let mut counters = self.chat_counters.lock().await;
        let count = counters.entry(chat_id).or_insert(0);
        *count += 1;
        *count
    }
}

/// Maneja los comandos registrados en `Command`.
pub async fn handle_command(
    bot: Bot,
    msg: Message,
    cmd: Command,
    state: Arc<AppState>,
) -> ResponseResult<()> {
    match cmd {
        Command::Help => {
            bot.send_message(msg.chat.id, Command::descriptions().to_string())
                .reply_to(msg.id)
                .await?;
        }
        Command::Resumen => {
            handle_resumen(&bot, &msg, &state).await?;
        }
        Command::Actividad => {
            handle_actividad(&bot, &msg, &state).await?;
        }
        Command::Meet => {
            handle_meet(&bot, &msg, &state).await?;
        }
        Command::Setmeet(description) => {
            handle_setmeet(&bot, &msg, &state, &description).await?;
        }
        Command::Dibujar(prompt) => {
            handle_dibujar(&bot, &msg, &state, &prompt).await?;
        }
    }

    Ok(())
}

/// Maneja mensajes de texto regulares: ingesta en SQLite + respuesta directa o espontánea.
pub async fn handle_message(bot: Bot, msg: Message, state: Arc<AppState>) -> ResponseResult<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    if user.is_bot {
        return Ok(());
    }

    let Some(raw_text) = msg.text() else {
        return Ok(());
    };
    let text = raw_text.trim();
    if text.is_empty() {
        return Ok(());
    }

    let chat_id = msg.chat.id.0;
    let user_id = i64::try_from(user.id.0).unwrap_or(i64::MAX);
    let display_name = format_display_name(user);
    let now_ts = Utc::now().timestamp();

    if let Err(err) =
        db::record_message(&state.db, chat_id, user_id, &display_name, text, now_ts).await
    {
        error!(error = %err, chat_id, user_id, "Error guardando mensaje en SQLite");
        return Ok(());
    }

    if is_direct_interaction(&msg, state.bot_id, &state.bot_username) {
        if !state.cooldown.try_acquire().await {
            bot.send_message(
                msg.chat.id,
                "Aguanta un pelito pues, parce, que me están poniendo a correr mucho. Dame unos segundos.",
            )
            .reply_to(msg.id)
            .await?;
            return Ok(());
        }

        let recent = match db::get_recent_messages(&state.db, chat_id, DIRECT_CONTEXT_LIMIT).await {
            Ok(msgs) => msgs,
            Err(err) => {
                error!(error = %err, "Error recuperando contexto directo");
                return Ok(());
            }
        };

        let history = compact_messages(&recent);
        let prompt = format!(
            "Alguien del grupo te habló directamente ({display_name}: \"{text}\").\n\
            Aquí están los últimos mensajes del chat para contexto:\n{history}\n\n\
            Responde con tu estilo de siempre, breve y directo."
        );

        match state.llm.generate_reply(&prompt).await {
            Ok(reply) => {
                bot.send_message(
                    msg.chat.id,
                    truncate_text(&reply, TELEGRAM_MAX_MESSAGE_CHARS),
                )
                .reply_to(msg.id)
                .await?;
            }
            Err(err) => {
                error!(error = %err, "Error generando respuesta directa");
            }
        }
        return Ok(());
    }

    if msg.chat.is_group() || msg.chat.is_supergroup() {
        let count = state.next_chat_message_count(chat_id).await;
        let roll: f64 = rand::thread_rng().gen();

        if should_trigger_spontaneous(count, state.spontaneous_every_n, roll)
            && state.cooldown.try_acquire().await
        {
            info!(
                chat_id,
                count, "Disparando intervención espontánea en el grupo"
            );
            trigger_spontaneous(&bot, msg.chat.id, &state).await?;
        }
    }

    Ok(())
}

async fn trigger_spontaneous(bot: &Bot, chat_id: ChatId, state: &AppState) -> ResponseResult<()> {
    let recent =
        match db::get_recent_messages(&state.db, chat_id.0, SPONTANEOUS_CONTEXT_LIMIT).await {
            Ok(msgs) if !msgs.is_empty() => msgs,
            Ok(_) => return Ok(()),
            Err(err) => {
                error!(error = %err, "Error cargando mensajes para intervención espontánea");
                return Ok(());
            }
        };

    let latest_event = match db::get_latest_event(&state.db, chat_id.0).await {
        Ok(ev) => ev,
        Err(err) => {
            warn!(error = %err, "No se pudo consultar el evento más reciente");
            None
        }
    };

    let history = compact_messages(&recent);
    let event_note = match latest_event {
        Some(ev) => format!("Próximo evento registrado: {}", ev.description),
        None => "No hay evento/meet agendado por ahora.".to_string(),
    };

    let prompt = format!(
        "Vas a soltar un comentario espontáneo en el chat grupal de furries de Medellín.\n\
        {event_note}\n\n\
        Últimos mensajes del grupo:\n{history}\n\n\
        Lanza un comentario corto, natural y divertido dirigido a quienes están hablando o conectando el tema con el grupo/meets."
    );

    match state.llm.generate_reply(&prompt).await {
        Ok(reply) => {
            bot.send_message(chat_id, truncate_text(&reply, TELEGRAM_MAX_MESSAGE_CHARS))
                .await?;
        }
        Err(err) => {
            error!(error = %err, "Error generando intervención espontánea");
        }
    }

    Ok(())
}

async fn handle_resumen(bot: &Bot, msg: &Message, state: &AppState) -> ResponseResult<()> {
    let messages =
        match db::get_recent_messages(&state.db, msg.chat.id.0, SUMMARY_HISTORY_LIMIT).await {
            Ok(rows) => rows,
            Err(err) => {
                error!(error = %err, "Error leyendo mensajes para /resumen");
                bot.send_message(
                    msg.chat.id,
                    "Se me enredó la base de datos buscando el chisme.",
                )
                .reply_to(msg.id)
                .await?;
                return Ok(());
            }
        };

    if messages.is_empty() {
        bot.send_message(
            msg.chat.id,
            "Todavía no hay mensajes guardados en este chat para resumir, parce.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    if !state.cooldown.try_acquire().await {
        bot.send_message(
            msg.chat.id,
            "Suave pues, apenas terminé de echar chisme. Espera unos segundos para otro /resumen.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    let compacted = compact_messages(&messages);
    let prompt = format!(
        "Resume los temas principales de estos últimos {} mensajes del grupo y menciona quiénes protagonizaron la charla.\n\n\
        Historial compactado:\n{compacted}",
        messages.len()
    );

    match state.llm.summarize_long_context(&prompt).await {
        Ok(summary) => {
            bot.send_message(
                msg.chat.id,
                truncate_text(&summary, TELEGRAM_MAX_MESSAGE_CHARS),
            )
            .reply_to(msg.id)
            .await?;
        }
        Err(err) => {
            error!(error = %err, "Error llamando a Gemini Flash para /resumen");
            bot.send_message(
                msg.chat.id,
                "Se me cayó la neurona de los resúmenes largos. Intenta en un ratico.",
            )
            .reply_to(msg.id)
            .await?;
        }
    }

    Ok(())
}

async fn handle_actividad(bot: &Bot, msg: &Message, state: &AppState) -> ResponseResult<()> {
    let report = match db::get_activity_report(&state.db, msg.chat.id.0, 5).await {
        Ok(rep) => rep,
        Err(err) => {
            error!(error = %err, "Error consultando actividad");
            bot.send_message(msg.chat.id, "No pude leer los números de la manada.")
                .reply_to(msg.id)
                .await?;
            return Ok(());
        }
    };

    if report.top_active.is_empty() {
        bot.send_message(
            msg.chat.id,
            "Aún no tengo suficientes mensajes registrados para armar el ranking.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    if !state.cooldown.try_acquire().await {
        bot.send_message(
            msg.chat.id,
            "Aguanta unos segundos antes de volver a boletear a la manada.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    let mut stats_text = String::from("Top 5 más activos:\n");
    for (idx, m) in report.top_active.iter().enumerate() {
        let _ = writeln!(
            stats_text,
            "{}. {} ({} mensajes)",
            idx + 1,
            m.display_name,
            m.message_count
        );
    }

    stats_text.push_str("\nTop 5 fantasmas (menos mensajes > 0):\n");
    for (idx, m) in report.ghosts.iter().enumerate() {
        let _ = writeln!(
            stats_text,
            "{}. {} ({} mensajes)",
            idx + 1,
            m.display_name,
            m.message_count
        );
    }

    let prompt = format!(
        "Con estos datos reales del grupo, bolétealos con humor paisa y cariño (tanto a los que no sueltan el teclado como a los fantasmas):\n\n{stats_text}"
    );

    match state.llm.generate_reply(&prompt).await {
        Ok(roast) => {
            bot.send_message(
                msg.chat.id,
                truncate_text(&roast, TELEGRAM_MAX_MESSAGE_CHARS),
            )
            .reply_to(msg.id)
            .await?;
        }
        Err(err) => {
            error!(error = %err, "Error generando boleteo en /actividad; enviando tabla plana");
            bot.send_message(
                msg.chat.id,
                truncate_text(&stats_text, TELEGRAM_MAX_MESSAGE_CHARS),
            )
            .reply_to(msg.id)
            .await?;
        }
    }

    Ok(())
}

async fn handle_meet(bot: &Bot, msg: &Message, state: &AppState) -> ResponseResult<()> {
    match db::get_latest_event(&state.db, msg.chat.id.0).await {
        Ok(Some(event)) => {
            let reply = format_meet_announcement(&event);
            bot.send_message(msg.chat.id, reply)
                .reply_to(msg.id)
                .await?;
        }
        Ok(None) => {
            bot.send_message(
                msg.chat.id,
                "Todavía no hay ninguna meet agendada, parce. Pueden crear una con /setmeet <descripción>.",
            )
            .reply_to(msg.id)
            .await?;
        }
        Err(err) => {
            error!(error = %err, "Error consultando último evento");
            bot.send_message(msg.chat.id, "No pude consultar la agenda de meets.")
                .reply_to(msg.id)
                .await?;
        }
    }
    Ok(())
}

async fn handle_setmeet(
    bot: &Bot,
    msg: &Message,
    state: &AppState,
    raw_description: &str,
) -> ResponseResult<()> {
    let description = raw_description.trim();
    if description.is_empty() {
        bot.send_message(
            msg.chat.id,
            "Falta la descripción, mor. Ejemplo: /setmeet Sábado 3pm en Ciudad del Río para parche y fotos.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    if description.chars().count() > MAX_MEET_DESC_CHARS {
        bot.send_message(
            msg.chat.id,
            "Eso parece una novela, parce. Resume la descripción a máximo 1000 caracteres.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    let created_by = msg
        .from
        .as_ref()
        .map(format_display_name)
        .unwrap_or_else(|| "Alguien del parche".to_string());
    let now_ts = Utc::now().timestamp();

    match db::create_event(&state.db, msg.chat.id.0, description, &created_by, now_ts).await {
        Ok(event) => {
            let text = format!(
                "¡Listo el pollo! Nueva meet registrada por {}:\n\n{}",
                event.created_by, event.description
            );
            bot.send_message(
                msg.chat.id,
                truncate_text(&text, TELEGRAM_MAX_MESSAGE_CHARS),
            )
            .reply_to(msg.id)
            .await?;
        }
        Err(err) => {
            error!(error = %err, "Error guardando evento en /setmeet");
            bot.send_message(msg.chat.id, "Uy, falló el guardado del evento en SQLite.")
                .reply_to(msg.id)
                .await?;
        }
    }

    Ok(())
}

async fn handle_dibujar(
    bot: &Bot,
    msg: &Message,
    state: &AppState,
    raw_prompt: &str,
) -> ResponseResult<()> {
    let prompt = raw_prompt.trim();
    if prompt.is_empty() {
        bot.send_message(
            msg.chat.id,
            "Dime qué quieres que dibuje pues. Ejemplo: /dibujar zorro tomando tinto en Medellín",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    if prompt.chars().count() > MAX_DRAW_PROMPT_CHARS {
        bot.send_message(
            msg.chat.id,
            "Ese prompt está muy largo, parce. Máximo 500 caracteres.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    if !state.cooldown.try_acquire().await {
        bot.send_message(
            msg.chat.id,
            "Suave con el pincel, espera unos segundos antes de pedir otro dibujo.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    let encoded = encode_uri_component(prompt);
    let url = format!("https://image.pollinations.ai/prompt/{encoded}");

    let response = match state.http.get(&url).send().await {
        Ok(resp) => resp,
        Err(err) => {
            error!(error = %err, "Error consultando Pollinations");
            bot.send_message(
                msg.chat.id,
                "Pollinations se quedó dormido y no respondió. Intenta en un ratico.",
            )
            .reply_to(msg.id)
            .await?;
            return Ok(());
        }
    };

    if !response.status().is_success() {
        warn!(status = %response.status(), "Pollinations devolvió error HTTP");
        bot.send_message(
            msg.chat.id,
            "No pude generar la imagen en este momento, intenta con otro prompt.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    let is_image = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("image/"));

    if !is_image {
        warn!("Pollinations no devolvió Content-Type de imagen");
        bot.send_message(
            msg.chat.id,
            "El servicio no devolvió una imagen válida. Intenta con otro prompt.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    if response
        .content_length()
        .is_some_and(|len| len > MAX_IMAGE_BYTES as u64)
    {
        bot.send_message(
            msg.chat.id,
            "La imagen salió muy pesada para enviarla por Telegram.",
        )
        .reply_to(msg.id)
        .await?;
        return Ok(());
    }

    let bytes = match response.bytes().await {
        Ok(b) if !b.is_empty() && b.len() <= MAX_IMAGE_BYTES => b,
        _ => {
            bot.send_message(
                msg.chat.id,
                "La imagen llegó vacía o demasiado pesada para Telegram.",
            )
            .reply_to(msg.id)
            .await?;
            return Ok(());
        }
    };

    let photo = InputFile::memory(bytes).file_name("dibujo.jpg");
    let caption = truncate_text(
        &format!("Aquí tienes pues: {prompt}"),
        TELEGRAM_MAX_CAPTION_CHARS,
    );
    bot.send_photo(msg.chat.id, photo)
        .caption(caption)
        .reply_to(msg.id)
        .await?;

    Ok(())
}

/// Formatea el nombre visible de un usuario de Telegram.
pub fn format_display_name(user: &User) -> String {
    let mut name = user.first_name.trim().to_string();
    if let Some(last) = user.last_name.as_deref().map(str::trim) {
        if !last.is_empty() {
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(last);
        }
    }

    if !name.is_empty() {
        return name;
    }

    if let Some(username) = user.username.as_deref().map(str::trim) {
        if !username.is_empty() {
            return format!("@{username}");
        }
    }

    format!("Usuario {}", user.id.0)
}

/// Compacta mensajes repetidos consecutivos (y agrupa ráfagas cortas del mismo usuario)
/// para ahorrar tokens antes de enviar el historial al LLM.
pub fn compact_messages(messages: &[StoredMessage]) -> String {
    #[derive(Clone)]
    struct CompactEntry {
        user_id: i64,
        display_name: String,
        normalized: String,
        text: String,
        repeats: usize,
    }

    let mut entries: Vec<CompactEntry> = Vec::new();

    for msg in messages {
        let normalized = normalize_whitespace(&msg.content);
        if normalized.is_empty() {
            continue;
        }

        let normalized_lower = normalized.to_lowercase();

        if let Some(last) = entries.last_mut() {
            if last.user_id == msg.user_id && last.normalized == normalized_lower {
                last.repeats += 1;
                continue;
            }
        }

        entries.push(CompactEntry {
            user_id: msg.user_id,
            display_name: msg.display_name.clone(),
            normalized: normalized_lower,
            text: normalized,
            repeats: 1,
        });
    }

    let mut lines: Vec<String> = Vec::new();
    let mut idx = 0;

    while idx < entries.len() {
        let author_id = entries[idx].user_id;
        let author_name = &entries[idx].display_name;
        let mut parts: Vec<String> = Vec::new();

        while idx < entries.len() && entries[idx].user_id == author_id && parts.len() < 4 {
            let entry = &entries[idx];
            if entry.repeats > 1 {
                parts.push(format!("{} (x{})", entry.text, entry.repeats));
            } else {
                parts.push(entry.text.clone());
            }
            idx += 1;
        }

        lines.push(format!("{author_name}: {}", parts.join(" | ")));
    }

    lines.join("\n")
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Determina si el mensaje menciona al bot o responde directamente a un mensaje del bot.
pub fn is_direct_interaction(msg: &Message, bot_id: UserId, bot_username: &str) -> bool {
    let is_reply_to_bot = msg
        .reply_to_message()
        .and_then(|replied| replied.from.as_ref())
        .is_some_and(|author| author.id == bot_id);

    if is_reply_to_bot {
        return true;
    }

    let Some(text) = msg.text() else {
        return false;
    };

    contains_bot_mention(text, bot_username)
}

/// Verifica si `text` contiene una mención exacta `@bot_username` (insensible a mayúsculas).
pub fn contains_bot_mention(text: &str, bot_username: &str) -> bool {
    let username = bot_username.trim().trim_start_matches('@');
    if username.is_empty() {
        return false;
    }

    let target = format!("@{}", username.to_lowercase());
    let lower = text.to_lowercase();

    let mut search_start = 0;
    while let Some(pos) = lower[search_start..].find(&target) {
        let abs_start = search_start + pos;
        let abs_end = abs_start + target.len();

        let prev_ok = abs_start == 0
            || !lower[..abs_start]
                .chars()
                .next_back()
                .is_some_and(is_username_char);
        let next_ok = abs_end == lower.len()
            || !lower[abs_end..]
                .chars()
                .next()
                .is_some_and(is_username_char);

        if prev_ok && next_ok {
            return true;
        }
        search_start = abs_end;
    }

    false
}

fn is_username_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

pub fn should_trigger_spontaneous(count: usize, every_n: usize, roll: f64) -> bool {
    every_n > 0 && count > 0 && count.is_multiple_of(every_n) && roll < SPONTANEOUS_PROBABILITY
}

pub fn format_meet_announcement(event: &EventRecord) -> String {
    format!(
        "¡Atención manada de Medellín! Se viene parche bueno:\n\n{}\n\nOrganiza/anunció: {} — ¡Vayan alistando las paticas pues!",
        event.description, event.created_by
    )
}

pub fn truncate_text(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let cut = max_chars.saturating_sub(3);
    let prefix: String = input.chars().take(cut).collect();
    format!("{prefix}...")
}

/// Codifica un texto en formato percent-encoding (RFC 3986) para URLs.
pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_msg(id: i64, user_id: i64, display_name: &str, content: &str) -> StoredMessage {
        StoredMessage {
            id,
            chat_id: -1001,
            user_id,
            display_name: display_name.to_string(),
            content: content.to_string(),
            created_at: 1_000 + id,
        }
    }

    #[tokio::test]
    async fn test_cooldown_gate_blocks_until_elapsed() {
        let gate = CooldownGate::new(Duration::from_secs(15));
        let t0 = Instant::now();

        assert!(gate.try_acquire_at(t0).await);
        assert!(!gate.try_acquire_at(t0 + Duration::from_secs(5)).await);
        assert!(!gate.try_acquire_at(t0 + Duration::from_secs(14)).await);
        assert!(gate.try_acquire_at(t0 + Duration::from_secs(15)).await);
        assert!(!gate.try_acquire_at(t0 + Duration::from_secs(16)).await);
    }

    #[test]
    fn test_compact_messages_collapses_repeats_and_bursts() {
        let msgs = vec![
            make_msg(1, 10, "Zorro", "jajaja"),
            make_msg(2, 10, "Zorro", "  JAJAJA "),
            make_msg(3, 10, "Zorro", "jajaja"),
            make_msg(4, 10, "Zorro", "qué parche hoy?"),
            make_msg(5, 20, "Lobo", "   "),
            make_msg(6, 20, "Lobo", "vamos a Ciudad del Río"),
        ];

        let compacted = compact_messages(&msgs);
        assert_eq!(
            compacted,
            "Zorro: jajaja (x3) | qué parche hoy?\nLobo: vamos a Ciudad del Río"
        );
    }

    #[test]
    fn test_contains_bot_mention() {
        assert!(contains_bot_mention(
            "Ey @FurryMedellinBot qué opinas?",
            "furrymedellinbot"
        ));
        assert!(contains_bot_mention(
            "@furrymedellinbot!",
            "@FurryMedellinBot"
        ));
        assert!(!contains_bot_mention(
            "hola @furrymedellinbot_fake",
            "furrymedellinbot"
        ));
        assert!(!contains_bot_mention(
            "correo@furrymedellinbot",
            "furrymedellinbot"
        ));
    }

    #[test]
    fn test_should_trigger_spontaneous() {
        assert!(should_trigger_spontaneous(90, 90, 0.44));
        assert!(!should_trigger_spontaneous(90, 90, 0.45));
        assert!(!should_trigger_spontaneous(89, 90, 0.10));
        assert!(should_trigger_spontaneous(180, 90, 0.0));
        assert!(!should_trigger_spontaneous(0, 90, 0.0));
    }

    #[test]
    fn test_encode_uri_component_and_truncate() {
        assert_eq!(
            encode_uri_component("zorro café #1"),
            "zorro%20caf%C3%A9%20%231"
        );
        assert_eq!(truncate_text("áéíóú", 4), "á...");
        assert_eq!(truncate_text("hola", 10), "hola");
    }
}
