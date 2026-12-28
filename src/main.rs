mod cooldown_phrases;
mod db;
mod handlers;
mod llm;
mod memory;

use anyhow::Context;
use chrono::Utc;
use std::{env, sync::Arc, time::Duration};
use teloxide::prelude::*;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::{
    handlers::{handle_command, handle_message, AppState, Command, StickerOdds},
    llm::LlmClient,
};

const CLEANUP_DAYS: i64 = 7;
const CLEANUP_INTERVAL_HOURS: u64 = 6;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Subcomandos de la memoria del grupo: se ejecutan en local y no arrancan el bot.
    let cli_args: Vec<String> = env::args().skip(1).collect();
    if cli_args.first().map(String::as_str) == Some("import-history") {
        return memory::run_import_history(&cli_args[1..]).await;
    }

    if cli_args.first().map(String::as_str) == Some("perfil") {
        return memory::profile::run_profile(&cli_args[1..]).await;
    }

    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:furry_medellin.db?mode=rwc".to_string());
    if cli_args.first().map(String::as_str) == Some("load-memory") {
        return memory::store::run_load_memory(
            &cli_args[1..],
            &database_url,
            Utc::now().timestamp(),
        )
        .await;
    }
    if cli_args.first().map(String::as_str) == Some("load-profiles") {
        return memory::facts::run_load_profiles(
            &cli_args[1..],
            &database_url,
            Utc::now().timestamp(),
        )
        .await;
    }
    // Un subcomando mal escrito no debe arrancar el bot: competiría con el de producción.
    if let Some(unknown) = cli_args.first() {
        anyhow::bail!("Subcomando desconocido: {unknown}");
    }
    let groq_api_key = env::var("GROQ_API_KEY").ok();
    let gemini_api_key = env::var("GEMINI_API_KEY").ok();
    let groq_model = env::var("GROQ_MODEL").ok();
    let gemini_model = env::var("GEMINI_MODEL").ok();

    let spontaneous_every_n = env::var("SPONTANEOUS_EVERY_N_MESSAGES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(90);

    let cooldown_seconds = env::var("COOLDOWN_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(15);

    // Sin ALLOWED_CHAT_ID la memoria del grupo queda desactivada.
    let allowed_chat_id = env::var("ALLOWED_CHAT_ID")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok());
    info!(
        memory_enabled = allowed_chat_id.is_some(),
        "Memoria del grupo"
    );

    info!("Inicializando SQLite en {database_url}...");
    let pool = db::init_pool(&database_url).await?;

    match db::cleanup_old_messages(&pool, CLEANUP_DAYS, Utc::now().timestamp()).await {
        Ok(initial_deleted) => {
            info!(
                initial_deleted,
                "Limpieza inicial de mensajes antiguos completada"
            );
        }
        Err(err) => {
            error!(error = %err, "Error en la limpieza inicial de mensajes antiguos");
        }
    }

    let cleanup_pool = pool.clone();
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(Duration::from_secs(CLEANUP_INTERVAL_HOURS * 3600));
        interval.tick().await;
        loop {
            interval.tick().await;
            match db::cleanup_old_messages(&cleanup_pool, CLEANUP_DAYS, Utc::now().timestamp())
                .await
            {
                Ok(deleted) => info!(
                    deleted,
                    "Limpieza periódica de mensajes (> 7 días) completada"
                ),
                Err(err) => error!(error = %err, "Error en limpieza periódica de mensajes"),
            }
            if let Err(err) =
                db::delete_expired_stickers(&cleanup_pool, Utc::now().timestamp()).await
            {
                error!(error = %err, "Error borrando stickers caducados");
            }
        }
    });

    let llm = LlmClient::new(groq_api_key, gemini_api_key, groq_model, gemini_model)?;
    let http = llm.http_client().clone();

    let bot = Bot::from_env();
    let me = bot
        .get_me()
        .await
        .context("Error obteniendo identidad del bot (revisa TELOXIDE_TOKEN)")?;
    let bot_username = me
        .username
        .clone()
        .unwrap_or_else(|| "furry_medellin_bot".to_string());

    info!(bot_id = me.id.0, username = %bot_username, "Bot conectado a Telegram");

    let state = Arc::new(AppState::new(
        pool,
        llm,
        http,
        me.id,
        bot_username,
        spontaneous_every_n,
        cooldown_seconds,
        allowed_chat_id,
        StickerOdds::from_values(
            env::var("STICKER_STEAL_PROBABILITY").ok(),
            env::var("STICKER_REUSE_PROBABILITY").ok(),
        ),
    ));

    let handler = Update::filter_message()
        .branch(teloxide::filter_command::<Command, _>().endpoint(handle_command))
        .branch(dptree::endpoint(handle_message));

    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![state])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;

    Ok(())
}
