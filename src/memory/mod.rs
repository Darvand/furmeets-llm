//! Importador local del historial del grupo: `furry-medellin-bot import-history`.
//!
//! Lee el export JSON de Telegram, lo trocea, extrae eventos y datos de miembros con un modelo de
//! Ollama en la propia máquina y escribe `memory.json`. El chat nunca sale del PC y no se escribe
//! ningún mensaje en los logs.

mod chunk;
pub mod dimensions;
mod events;
mod export;
mod extract;
pub mod facts;
pub mod learning;
mod ollama;
pub mod profile;
pub mod recall;
mod reduce;
mod social;
mod species;
pub mod store;

use anyhow::{bail, Context};
use chrono::DateTime;
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use chunk::{build_chunks, Chunk, ChunkConfig};
use export::{load_corpus, ChatMessage, LoadOptions};
use extract::{extract_chunk, Progress, ProgressEntry, EXTRACTION_VERSION};
use ollama::{OllamaClient, DEFAULT_BASE_URL, DEFAULT_MODEL};
use reduce::{
    aggregate_members, build_member_out, generate_profile, merge_events, MemberFacts, MemoryFile,
    MemoryOut, SourceInfo,
};

/// Con menos datos que esto el modelo rellena con frases genéricas: mejor no generar el perfil.
const MIN_FACTS_FOR_PROFILE: usize = 3;

/// Segundos por tramo, medidos en una RTX 3080 con qwen3:8b (solo para estimar el tiempo).
const SECONDS_PER_CHUNK_ESTIMATE: u64 = 12;

pub const HELP: &str = "\
Uso: furry-medellin-bot import-history --input <result.json> [opciones]

Procesa el export JSON de Telegram con Ollama (local) y genera memory.json.

Opciones:
  --input <ruta>               Export de Telegram (obligatorio)
  --output <ruta>              Salida (por defecto import/memory.json)
  --progress <ruta>            Progreso reanudable (por defecto import/historial.progress.jsonl)
  --months <n>                 Meses hacia atrás desde el último mensaje (6)
  --model <nombre>             Modelo de Ollama (qwen3:8b)
  --ollama-url <url>           Servidor de Ollama (http://localhost:11434)
  --allow-remote               Permite un Ollama que no sea local (envía el chat fuera de este PC)
  --num-ctx <n>                Contexto del modelo (8192)
  --exclude-name <nombre>      Excluye una cuenta por nombre (repetible), p. ej. los bots
  --exclude-id <id>            Excluye una cuenta por id de Telegram (repetible)
  --min-words <n>              Descarta mensajes con menos palabras (3)
  --chunk-chars <n>            Tamaño máximo de cada tramo en caracteres (12000)
  --gap-hours <n>              Silencio que corta un tramo (3)
  --min-importance <1-5>       Importancia mínima de un recuerdo (3)
  --max-memories <n>           Máximo de recuerdos (200)
  --min-member-messages <n>    Mensajes mínimos para generar un perfil (150; 20 con --pilot)
  --min-nickname-chunks <n>    Tramos distintos para confirmar un apodo (2)
  --pilot <n>                  Procesa solo n mensajes seguidos del medio del historial
  --dry-run                    Solo muestra cuántos tramos y cuánto tardaría; no llama a Ollama
  --restart                    Ignora el progreso guardado y empieza de cero
  -h, --help                   Esta ayuda
";

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub input: PathBuf,
    pub output: PathBuf,
    pub progress: PathBuf,
    pub months: u32,
    pub model: String,
    pub ollama_url: String,
    pub allow_remote: bool,
    pub num_ctx: u32,
    pub exclude_names: Vec<String>,
    pub exclude_ids: Vec<i64>,
    pub chunk: ChunkConfig,
    pub min_importance: i64,
    pub max_memories: usize,
    pub min_member_messages: usize,
    pub min_nickname_chunks: usize,
    pub pilot: Option<usize>,
    pub dry_run: bool,
    pub restart: bool,
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Help,
    Run(Box<Args>),
}

fn number<T: std::str::FromStr>(flag: &str, value: Option<&String>) -> anyhow::Result<T> {
    let value = value.with_context(|| format!("{flag} necesita un valor"))?;
    value
        .parse()
        .map_err(|_| anyhow::anyhow!("valor inválido para {flag}: {value}"))
}

fn text(flag: &str, value: Option<&String>) -> anyhow::Result<String> {
    Ok(value
        .with_context(|| format!("{flag} necesita un valor"))?
        .clone())
}

pub fn parse_args(raw: &[String]) -> anyhow::Result<Parsed> {
    let mut input: Option<PathBuf> = None;
    let mut output = PathBuf::from("import/memory.json");
    let mut progress = PathBuf::from("import/historial.progress.jsonl");
    let mut months = 6u32;
    let mut model = DEFAULT_MODEL.to_string();
    let mut ollama_url = DEFAULT_BASE_URL.to_string();
    let mut allow_remote = false;
    let mut num_ctx = 8192u32;
    let mut exclude_names = Vec::new();
    let mut exclude_ids = Vec::new();
    let mut chunk = ChunkConfig::default();
    let mut min_importance = 3i64;
    let mut max_memories = 200usize;
    let mut min_member_messages: Option<usize> = None;
    let mut min_nickname_chunks = 2usize;
    let mut pilot: Option<usize> = None;
    let mut dry_run = false;
    let mut restart = false;

    let mut it = raw.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--input" => input = Some(PathBuf::from(text(flag, it.next())?)),
            "--output" => output = PathBuf::from(text(flag, it.next())?),
            "--progress" => progress = PathBuf::from(text(flag, it.next())?),
            "--months" => months = number(flag, it.next())?,
            "--model" => model = text(flag, it.next())?,
            "--ollama-url" => ollama_url = text(flag, it.next())?,
            "--allow-remote" => allow_remote = true,
            "--num-ctx" => num_ctx = number(flag, it.next())?,
            "--exclude-name" => exclude_names.push(text(flag, it.next())?),
            "--exclude-id" => exclude_ids.push(number(flag, it.next())?),
            "--min-words" => chunk.min_words = number(flag, it.next())?,
            "--chunk-chars" => chunk.max_chars = number(flag, it.next())?,
            "--gap-hours" => chunk.gap_secs = number::<i64>(flag, it.next())? * 3600,
            "--min-importance" => min_importance = number(flag, it.next())?,
            "--max-memories" => max_memories = number(flag, it.next())?,
            "--min-member-messages" => min_member_messages = Some(number(flag, it.next())?),
            "--min-nickname-chunks" => min_nickname_chunks = number(flag, it.next())?,
            "--pilot" => pilot = Some(number(flag, it.next())?),
            "--dry-run" => dry_run = true,
            "--restart" => restart = true,
            other => bail!("opción desconocida: {other} (usa --help)"),
        }
    }

    let input = input.context("falta --input <result.json> (usa --help)")?;
    if months == 0 {
        bail!("--months debe ser mayor que 0");
    }
    if !(1..=5).contains(&min_importance) {
        bail!("--min-importance debe estar entre 1 y 5");
    }
    if chunk.max_chars < 1_000 {
        bail!("--chunk-chars debe ser al menos 1000");
    }

    let min_member_messages = min_member_messages.unwrap_or(if pilot.is_some() { 20 } else { 150 });
    Ok(Parsed::Run(Box::new(Args {
        input,
        output,
        progress,
        months,
        model,
        ollama_url,
        allow_remote,
        num_ctx,
        exclude_names,
        exclude_ids,
        chunk,
        min_importance,
        max_memories,
        min_member_messages,
        min_nickname_chunks,
        pilot,
        dry_run,
        restart,
    })))
}

fn format_date(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn format_duration(secs: u64) -> String {
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    if h > 0 {
        format!("{h} h {m:02} min")
    } else {
        format!("{m} min")
    }
}

/// Une los parámetros que cambian el resultado; si cambian, el progreso guardado no sirve.
fn fingerprint(args: &Args, input_len: u64) -> String {
    format!(
        "v{}|len={input_len}|months={}|model={}|ctx={}|minw={}|chars={}|gap={}|pilot={:?}|names={:?}|ids={:?}",
        EXTRACTION_VERSION,
        args.months,
        args.model,
        args.num_ctx,
        args.chunk.min_words,
        args.chunk.max_chars,
        args.chunk.gap_secs,
        args.pilot,
        args.exclude_names,
        args.exclude_ids,
    )
}

/// Con `--pilot` se toman `n` mensajes seguidos del medio (así la conversación conserva contexto).
fn pilot_slice(messages: Vec<ChatMessage>, n: usize) -> Vec<ChatMessage> {
    if n >= messages.len() {
        return messages;
    }
    let start = (messages.len() - n) / 2;
    messages.into_iter().skip(start).take(n).collect()
}

fn recount(speakers: &mut [export::Speaker], messages: &[ChatMessage]) {
    for s in speakers.iter_mut() {
        s.message_count = 0;
    }
    for m in messages {
        speakers[m.speaker].message_count += 1;
    }
}

pub async fn run_import_history(raw_args: &[String]) -> anyhow::Result<()> {
    let args = match parse_args(raw_args)? {
        Parsed::Help => {
            print!("{HELP}");
            return Ok(());
        }
        Parsed::Run(args) => *args,
    };

    println!("Leyendo {} ...", args.input.display());
    let corpus = load_corpus(
        &args.input,
        &LoadOptions {
            months: args.months,
            exclude_names: args.exclude_names.clone(),
            exclude_ids: args.exclude_ids.clone(),
            max_message_chars: export::MAX_MESSAGE_CHARS,
        },
    )?;
    let export::Corpus {
        mut messages,
        mut speakers,
        stats,
    } = corpus;
    println!(
        "Mensajes en el export: {} · en los últimos {} meses: {} · de cuentas excluidas: {} · usables: {}",
        stats.total_messages, args.months, stats.in_window, stats.excluded, stats.kept
    );
    if messages.is_empty() {
        bail!("no hay mensajes que procesar");
    }

    if let Some(n) = args.pilot {
        messages = pilot_slice(messages, n);
        recount(&mut speakers, &messages);
        println!(
            "Piloto: {} mensajes seguidos del medio del historial",
            messages.len()
        );
    }
    let first_ts = messages[0].ts;
    let last_ts = messages[messages.len() - 1].ts;
    let message_total = messages.len();

    let chunks = build_chunks(&messages, &speakers, &args.chunk);
    let approx_tokens: usize =
        chunks.iter().map(|c| c.text.chars().count()).sum::<usize>() * 10 / 33;
    let eta = chunks.len() as u64 * SECONDS_PER_CHUNK_ESTIMATE;
    println!(
        "{} tramos (~{} tokens). Tiempo estimado: {} (a ~{SECONDS_PER_CHUNK_ESTIMATE} s por tramo)",
        chunks.len(),
        approx_tokens,
        format_duration(eta)
    );
    if chunks.is_empty() {
        bail!("no quedaron tramos con texto suficiente");
    }
    if args.dry_run {
        println!("--dry-run: no se llamó a Ollama.");
        return Ok(());
    }

    let client = OllamaClient::new(
        &args.ollama_url,
        &args.model,
        args.num_ctx,
        args.allow_remote,
    )?;
    client.check().await?;

    let input_len = std::fs::metadata(&args.input)?.len();
    let mut progress =
        Progress::open(&args.progress, &fingerprint(&args, input_len), args.restart)?;
    let already = chunks.iter().filter(|c| progress.is_done(c)).count();
    if already > 0 {
        println!(
            "Reanudando: {already} de {} tramos ya procesados.",
            chunks.len()
        );
    }

    let failed = extract_all(&client, &chunks, &mut progress).await?;
    if failed > 0 {
        bail!(
            "{failed} tramos fallaron. Vuelve a ejecutar el mismo comando: se reintentan solo esos."
        );
    }

    reduce_and_write(
        &args,
        &client,
        &speakers,
        &progress,
        &chunks,
        first_ts,
        last_ts,
        message_total,
    )
    .await
}

async fn extract_all(
    client: &OllamaClient,
    chunks: &[Chunk],
    progress: &mut Progress,
) -> anyhow::Result<usize> {
    let pending: Vec<&Chunk> = chunks.iter().filter(|c| !progress.is_done(c)).collect();
    let started = Instant::now();
    let mut failed = 0usize;

    for (i, chunk) in pending.iter().enumerate() {
        match extract_chunk(client, chunk).await {
            Ok(result) => progress.record(ProgressEntry {
                chunk: chunk.index,
                start_ts: chunk.start_ts,
                end_ts: chunk.end_ts,
                result,
            })?,
            Err(err) => {
                failed += 1;
                // Sin contenido del chat: solo el número de tramo y el error.
                tracing::warn!(chunk = chunk.index, error = %err, "Tramo fallido");
            }
        }
        let done = i + 1;
        if done % 10 == 0 || done == pending.len() {
            let per_chunk = started.elapsed().as_secs_f64() / done as f64;
            let left = ((pending.len() - done) as f64 * per_chunk) as u64;
            println!(
                "  tramo {done}/{} · quedan ~{}",
                pending.len(),
                format_duration(left)
            );
        }
    }
    Ok(failed)
}

#[allow(clippy::too_many_arguments)]
async fn reduce_and_write(
    args: &Args,
    client: &OllamaClient,
    speakers: &[export::Speaker],
    progress: &Progress,
    chunks: &[Chunk],
    first_ts: i64,
    last_ts: i64,
    message_total: usize,
) -> anyhow::Result<()> {
    // Solo los tramos de esta corrida (el progreso puede traer otros si cambió el piloto).
    let entries: Vec<ProgressEntry> = progress
        .done
        .iter()
        .filter(|e| {
            chunks
                .iter()
                .any(|c| c.index == e.chunk && c.start_ts == e.start_ts)
        })
        .cloned()
        .collect();

    let merged = merge_events(&entries, args.min_importance, args.max_memories);
    println!(
        "Recuerdos: {} (importancia ≥ {})",
        merged.len(),
        args.min_importance
    );
    let memories: Vec<MemoryOut> = merged
        .iter()
        .map(|m| MemoryOut {
            kind: m.kind.clone(),
            title: m.title.clone(),
            detail: m.detail.clone(),
            date: format_date(m.first_ts),
            importance: m.importance.clamp(1, 5) as u8,
            participants: m
                .participants
                .iter()
                .filter_map(|&i| speakers.get(i).map(|s| s.telegram_id))
                .collect(),
            mentions: m.mentions,
        })
        .collect();

    let facts = aggregate_members(&entries, speakers.len(), args.min_nickname_chunks);
    let eligible: Vec<usize> = (0..speakers.len())
        .filter(|&i| {
            speakers[i].message_count >= args.min_member_messages
                && facts[i].facts.len() >= MIN_FACTS_FOR_PROFILE
        })
        .collect();
    println!("Perfiles a generar: {}", eligible.len());

    let mut profiles: Vec<Option<String>> = vec![None; speakers.len()];
    for (n, &i) in eligible.iter().enumerate() {
        match generate_profile(client, &speakers[i].name, &facts[i]).await {
            Ok(p) if !p.trim().is_empty() => profiles[i] = Some(p),
            Ok(_) => tracing::warn!(speaker = i, "Perfil vacío"),
            Err(err) => tracing::warn!(speaker = i, error = %err, "No se pudo generar un perfil"),
        }
        if (n + 1) % 10 == 0 || n + 1 == eligible.len() {
            println!("  perfil {}/{}", n + 1, eligible.len());
        }
    }

    let empty = MemberFacts::default();
    let members = speakers
        .iter()
        .enumerate()
        .map(|(i, s)| build_member_out(s, facts.get(i).unwrap_or(&empty), profiles[i].take()))
        .collect();

    let file = MemoryFile {
        version: 1,
        generated_at: chrono::Utc::now().to_rfc3339(),
        source: SourceInfo {
            months: args.months,
            from: format_date(first_ts),
            to: format_date(last_ts),
            messages: message_total,
            chunks: chunks.len(),
            model: client.model().to_string(),
        },
        members,
        memories,
    };
    write_atomic(&args.output, &serde_json::to_string_pretty(&file)?)?;
    println!("Listo: {}", args.output.display());
    println!("Revisa el archivo a mano antes de cargarlo: contiene datos personales del grupo.");
    Ok(())
}

/// Escribe en un temporal y renombra, para no dejar un `memory.json` a medias.
fn write_atomic(path: &Path, content: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn run(list: &[&str]) -> Args {
        match parse_args(&args(list)).unwrap() {
            Parsed::Run(a) => *a,
            Parsed::Help => panic!("se esperaba Run"),
        }
    }

    #[test]
    fn valores_por_defecto() {
        let a = run(&["--input", "chat.json"]);
        assert_eq!(a.input, PathBuf::from("chat.json"));
        assert_eq!(a.months, 6);
        assert_eq!(a.model, "qwen3:8b");
        assert_eq!(a.min_member_messages, 150);
        assert_eq!(a.chunk.gap_secs, 3 * 3600);
        assert!(!a.dry_run && !a.allow_remote && a.pilot.is_none());
    }

    #[test]
    fn el_piloto_baja_el_minimo_de_mensajes_por_perfil() {
        assert_eq!(
            run(&["--input", "c.json", "--pilot", "2000"]).min_member_messages,
            20
        );
        let a = run(&[
            "--input",
            "c.json",
            "--pilot",
            "2000",
            "--min-member-messages",
            "5",
        ]);
        assert_eq!(a.min_member_messages, 5);
    }

    #[test]
    fn opciones_repetibles_y_numericas() {
        let a = run(&[
            "--input",
            "c.json",
            "--exclude-name",
            "Mailo",
            "--exclude-name",
            "Otro",
            "--exclude-id",
            "42",
            "--gap-hours",
            "2",
            "--months",
            "3",
            "--dry-run",
        ]);
        assert_eq!(a.exclude_names, vec!["Mailo", "Otro"]);
        assert_eq!(a.exclude_ids, vec![42]);
        assert_eq!(a.chunk.gap_secs, 7200);
        assert_eq!(a.months, 3);
        assert!(a.dry_run);
    }

    #[test]
    fn rechaza_argumentos_invalidos() {
        assert!(parse_args(&args(&[])).is_err()); // falta --input
        assert!(parse_args(&args(&["--input"])).is_err()); // falta el valor
        assert!(parse_args(&args(&["--input", "c.json", "--months", "x"])).is_err());
        assert!(parse_args(&args(&["--input", "c.json", "--months", "0"])).is_err());
        assert!(parse_args(&args(&["--input", "c.json", "--min-importance", "9"])).is_err());
        assert!(parse_args(&args(&["--input", "c.json", "--nope"])).is_err());
    }

    #[test]
    fn la_ayuda_no_exige_input() {
        assert_eq!(parse_args(&args(&["--help"])).unwrap(), Parsed::Help);
    }

    #[test]
    fn el_piloto_toma_mensajes_seguidos_del_medio() {
        let msgs: Vec<ChatMessage> = (0..100)
            .map(|i| ChatMessage {
                ts: i,
                speaker: 0,
                text: i.to_string(),
                ..Default::default()
            })
            .collect();
        let slice = pilot_slice(msgs.clone(), 20);
        assert_eq!(slice.len(), 20);
        assert_eq!(slice[0].ts, 40);
        assert_eq!(slice[19].ts, 59);
        assert_eq!(pilot_slice(msgs, 500).len(), 100);
    }

    #[test]
    fn la_huella_cambia_con_la_configuracion() {
        let a = run(&["--input", "c.json"]);
        let b = run(&["--input", "c.json", "--model", "otro"]);
        assert_ne!(fingerprint(&a, 10), fingerprint(&b, 10));
        assert_ne!(fingerprint(&a, 10), fingerprint(&a, 11));
        assert_eq!(fingerprint(&a, 10), fingerprint(&a, 10));
    }

    #[test]
    fn formatea_duraciones() {
        assert_eq!(format_duration(90 * 60), "1 h 30 min");
        assert_eq!(format_duration(5 * 60), "5 min");
    }

    #[test]
    fn escritura_atomica() {
        let dir = std::env::temp_dir().join(format!("memoria-out-{}", std::process::id()));
        let path = dir.join("sub").join("memory.json");
        write_atomic(&path, "{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        assert!(!path.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
