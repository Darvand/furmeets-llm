//! Lectura del export JSON de Telegram Desktop y limpieza de privacidad.
//!
//! El archivo puede pesar cientos de MB, así que se recorre en streaming con serde (nunca se carga
//! como un `Value` ni como un `String` completo). Nada de lo que se lee se escribe en los logs.

use anyhow::Context;
use chrono::{Months, NaiveDateTime};
use regex::Regex;
use serde::{
    de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::File,
    io::BufReader,
    path::Path,
    sync::OnceLock,
};

/// Máximo de caracteres que se conservan de cada mensaje (los muy largos son pegados y ruido).
pub const MAX_MESSAGE_CHARS: usize = 300;

#[derive(Debug, Deserialize)]
struct RawMessage {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    reply_to_message_id: Option<i64>,
    #[serde(default)]
    forwarded_from: serde_json::Value,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    from_id: Option<String>,
    #[serde(default)]
    text: serde_json::Value,
    /// Mensajes de servicio: `pin_message` y el id del mensaje fijado.
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    message_id: Option<i64>,
    #[serde(default)]
    poll: serde_json::Value,
    #[serde(default)]
    reactions: serde_json::Value,
}

/// Mensaje de usuario ya limpio.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatMessage {
    /// Id del mensaje en el export.
    pub id: i64,
    /// Id del mensaje al que responde.
    pub reply_to: Option<i64>,
    /// Ids de Telegram mencionados sin `@username` (menciones por nombre).
    pub mentions: Vec<i64>,
    /// Reenviado: el texto no es de quien lo envía.
    pub forwarded: bool,
    /// Ids de quienes reaccionaron (el export solo trae los más recientes).
    pub reactors: Vec<i64>,
    /// Segundos Unix (la hora local del export se trata como UTC; solo importan las diferencias).
    pub ts: i64,
    /// Índice dentro de `Corpus::speakers`.
    pub speaker: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Speaker {
    /// Id numérico de Telegram (de `from_id = "user<id>"`).
    pub telegram_id: i64,
    /// Nombre más frecuente.
    pub name: String,
    /// Todos los nombres con los que apareció, el más frecuente primero.
    pub aliases: Vec<String>,
    pub message_count: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadStats {
    pub total_messages: usize,
    pub in_window: usize,
    pub excluded: usize,
    pub kept: usize,
}

#[derive(Debug)]
pub struct Corpus {
    pub messages: Vec<ChatMessage>,
    pub speakers: Vec<Speaker>,
    pub stats: LoadStats,
}

pub struct LoadOptions {
    /// Meses hacia atrás, contados desde el último mensaje del export.
    pub months: u32,
    /// Nombres (cualquier alias, sin distinguir mayúsculas) de cuentas a excluir, p. ej. bots.
    pub exclude_names: Vec<String>,
    /// Ids de Telegram a excluir.
    pub exclude_ids: Vec<i64>,
    /// Máximo de caracteres por mensaje.
    pub max_message_chars: usize,
}

// ---------------------------------------------------------------------------------------------
// Limpieza de texto
// ---------------------------------------------------------------------------------------------

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s<>"]+"#).expect("regex url"))
}

fn email_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[a-z0-9._%+-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)+\b").expect("regex email")
    })
}

fn phone_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\+?\d[\d\s().-]{6,}\d").expect("regex telefono"))
}

/// Quita datos personales (enlaces, correos y teléfonos) y normaliza espacios.
/// Los números con menos de 9 dígitos (fechas, precios, estaturas) se conservan.
#[cfg(test)]
pub fn clean_text(raw: &str) -> String {
    clean_text_up_to(raw, MAX_MESSAGE_CHARS)
}

fn clean_text_up_to(raw: &str, max_chars: usize) -> String {
    let no_urls = url_regex().replace_all(raw, "[enlace]");
    let no_emails = email_regex().replace_all(&no_urls, "[correo]");
    let no_phones = phone_regex().replace_all(&no_emails, |caps: &regex::Captures| {
        let digits = caps[0].chars().filter(|c| c.is_ascii_digit()).count();
        if digits >= 9 {
            "[tel]".to_string()
        } else {
            caps[0].to_string()
        }
    });
    let collapsed = no_phones.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > max_chars {
        collapsed.chars().take(max_chars).collect()
    } else {
        collapsed
    }
}

/// `text` es un string o una lista de fragmentos (strings u objetos con `text`).
pub fn flatten_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .map(|p| match p {
                serde_json::Value::String(s) => s.as_str(),
                serde_json::Value::Object(o) => {
                    o.get("text").and_then(|t| t.as_str()).unwrap_or("")
                }
                _ => "",
            })
            .collect(),
        _ => String::new(),
    }
}

/// Un mensaje solo con marcadores (`[enlace]`, `[tel]`...) no aporta contenido.
pub fn is_only_placeholders(text: &str) -> bool {
    text.split_whitespace()
        .all(|w| matches!(w, "[enlace]" | "[correo]" | "[tel]"))
}

/// Ids de las menciones por nombre (`mention_name`) dentro de `text`.
fn mentioned_ids(value: &serde_json::Value) -> Vec<i64> {
    let Some(parts) = value.as_array() else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|p| p.get("user_id").and_then(|id| id.as_i64()))
        .collect()
}

/// `from_id` de usuario ("user123") a su número. Canales, anónimos y otros devuelven `None`.
pub fn parse_user_id(from_id: &str) -> Option<i64> {
    from_id.strip_prefix("user")?.parse().ok()
}

fn reactor_ids(reactions: &serde_json::Value) -> Vec<i64> {
    let mut ids: Vec<i64> = reactions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("recent")?.as_array())
        .flatten()
        .filter_map(|who| parse_user_id(who.get("from_id")?.as_str()?))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// "Encuesta: pregunta [opción: votos, ...]". El export no dice quién votó qué.
fn poll_text(poll: &serde_json::Value) -> Option<String> {
    let question = poll.get("question").map(flatten_text)?;
    let answers: Vec<String> = poll
        .get("answers")?
        .as_array()?
        .iter()
        .filter_map(|a| {
            let text = a.get("text").map(flatten_text)?;
            let voters = a.get("voters").and_then(|v| v.as_u64()).unwrap_or(0);
            Some(format!("{text}: {voters}"))
        })
        .collect();
    Some(format!("Encuesta: {question} [{}]", answers.join(", ")))
}

/// Un mensaje fijado en el grupo.
#[derive(Debug, Clone, Default)]
pub struct Pinned {
    pub id: i64,
    /// Cuándo se publicó.
    pub ts: i64,
    pub author: Option<i64>,
    pub text: String,
    /// Pregunta y opciones, si es una encuesta.
    pub poll: Option<String>,
    pub reactors: Vec<i64>,
}

/// Mensajes fijados dentro de la ventana. Recorre el archivo dos veces porque el aviso de fijado
/// llega después del mensaje.
pub fn load_pins(path: &Path, months: u32, max_chars: usize) -> anyhow::Result<Vec<Pinned>> {
    let open = || -> anyhow::Result<BufReader<File>> {
        let file =
            File::open(path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
        Ok(BufReader::with_capacity(1 << 20, file))
    };
    load_pins_from(open()?, open()?, months, max_chars)
}

fn load_pins_from<R: std::io::Read>(
    first: R,
    second: R,
    months: u32,
    max_chars: usize,
) -> anyhow::Result<Vec<Pinned>> {
    let mut pins: Vec<(NaiveDateTime, i64)> = Vec::new();
    let mut latest: Option<NaiveDateTime> = None;
    stream_messages(first, |raw| {
        let Some(dt) = parse_date(&raw.date) else {
            return;
        };
        latest = latest.max(Some(dt));
        if raw.action.as_deref() == Some("pin_message") {
            pins.extend(raw.message_id.map(|id| (dt, id)));
        }
    })?;
    let latest = latest.context("el export no contiene mensajes con fecha")?;
    let cutoff = latest
        .checked_sub_months(Months::new(months))
        .unwrap_or(latest);
    let wanted: HashSet<i64> = pins
        .into_iter()
        .filter(|(dt, _)| *dt >= cutoff)
        .map(|(_, id)| id)
        .collect();

    let mut out = Vec::new();
    stream_messages(second, |raw| {
        if raw.kind != "message" || !wanted.contains(&raw.id) {
            return;
        }
        let Some(dt) = parse_date(&raw.date) else {
            return;
        };
        out.push(Pinned {
            id: raw.id,
            ts: dt.and_utc().timestamp(),
            author: raw.from_id.as_deref().and_then(parse_user_id),
            text: clean_text_up_to(&flatten_text(&raw.text), max_chars),
            poll: poll_text(&raw.poll).map(|p| clean_text_up_to(&p, max_chars)),
            reactors: reactor_ids(&raw.reactions),
        });
    })?;
    out.sort_by_key(|p| p.ts);
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Lectura en streaming
// ---------------------------------------------------------------------------------------------

struct MessagesSeed<'a, F: FnMut(RawMessage)> {
    on_message: &'a mut F,
}

impl<'de, 'a, F: FnMut(RawMessage)> DeserializeSeed<'de> for MessagesSeed<'a, F> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, 'a, F: FnMut(RawMessage)> Visitor<'de> for MessagesSeed<'a, F> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("una lista de mensajes")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(msg) = seq.next_element::<RawMessage>()? {
            (self.on_message)(msg);
        }
        Ok(())
    }
}

struct RootVisitor<'a, F: FnMut(RawMessage)> {
    on_message: &'a mut F,
}

impl<'de, 'a, F: FnMut(RawMessage)> Visitor<'de> for RootVisitor<'a, F> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("el objeto raíz del export de Telegram")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let on_message = self.on_message;
        while let Some(key) = map.next_key::<String>()? {
            if key == "messages" {
                map.next_value_seed(MessagesSeed {
                    on_message: &mut *on_message,
                })?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

fn stream_messages<R: std::io::Read>(
    reader: R,
    mut on_message: impl FnMut(RawMessage),
) -> anyhow::Result<()> {
    let mut de = serde_json::Deserializer::from_reader(reader);
    de.deserialize_map(RootVisitor {
        on_message: &mut on_message,
    })
    .context("el archivo no tiene el formato del export de Telegram")?;
    Ok(())
}

fn parse_date(date: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M:%S").ok()
}

struct Candidate {
    msg_id: i64,
    reply_to: Option<i64>,
    mentions: Vec<i64>,
    forwarded: bool,
    reactors: Vec<i64>,
    ts: i64,
    id: i64,
    name: String,
    text: String,
}

/// Lee `path`, limpia, filtra la ventana de `months` meses y excluye cuentas.
pub fn load_corpus(path: &Path, opts: &LoadOptions) -> anyhow::Result<Corpus> {
    let file = File::open(path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
    load_corpus_from(BufReader::with_capacity(1 << 20, file), opts)
}

pub fn load_corpus_from<R: std::io::Read>(reader: R, opts: &LoadOptions) -> anyhow::Result<Corpus> {
    let mut stats = LoadStats::default();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut latest: Option<NaiveDateTime> = None;

    stream_messages(reader, |raw| {
        if raw.kind != "message" {
            return;
        }
        stats.total_messages += 1;
        let Some(dt) = parse_date(&raw.date) else {
            return;
        };
        if latest.is_none_or(|l| dt > l) {
            latest = Some(dt);
        }
        let Some(id) = raw.from_id.as_deref().and_then(parse_user_id) else {
            return;
        };
        let text = clean_text_up_to(&flatten_text(&raw.text), opts.max_message_chars);
        if text.is_empty() || is_only_placeholders(&text) {
            return;
        }
        candidates.push(Candidate {
            msg_id: raw.id,
            reply_to: raw.reply_to_message_id,
            mentions: mentioned_ids(&raw.text),
            forwarded: !raw.forwarded_from.is_null(),
            reactors: reactor_ids(&raw.reactions),
            ts: dt.and_utc().timestamp(),
            id,
            name: raw.from.unwrap_or_default().trim().to_string(),
            text,
        });
    })?;

    let latest = latest.context("el export no contiene mensajes con fecha")?;
    let cutoff = latest
        .checked_sub_months(Months::new(opts.months))
        .unwrap_or(latest)
        .and_utc()
        .timestamp();
    candidates.retain(|c| c.ts >= cutoff);
    candidates.sort_by_key(|c| c.ts);
    stats.in_window = candidates.len();

    // Nombres usados por cada cuenta, para excluir por alias y para el nombre canónico.
    let mut names: HashMap<i64, HashMap<String, usize>> = HashMap::new();
    for c in &candidates {
        *names
            .entry(c.id)
            .or_default()
            .entry(c.name.clone())
            .or_insert(0) += 1;
    }
    let excluded_names: HashSet<String> = opts
        .exclude_names
        .iter()
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    let excluded_ids: HashSet<i64> = opts
        .exclude_ids
        .iter()
        .copied()
        .chain(names.iter().filter_map(|(id, aliases)| {
            aliases
                .keys()
                .any(|a| excluded_names.contains(&a.to_lowercase()))
                .then_some(*id)
        }))
        .collect();

    let mut index_of: HashMap<i64, usize> = HashMap::new();
    let mut speakers: Vec<Speaker> = Vec::new();
    let mut messages: Vec<ChatMessage> = Vec::new();

    for c in candidates {
        if excluded_ids.contains(&c.id) {
            stats.excluded += 1;
            continue;
        }
        let speaker = *index_of.entry(c.id).or_insert_with(|| {
            let mut aliases: Vec<(&String, &usize)> = names[&c.id].iter().collect();
            aliases.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let aliases: Vec<String> = aliases
                .into_iter()
                .map(|(n, _)| n.clone())
                .filter(|n| !n.is_empty())
                .collect();
            speakers.push(Speaker {
                telegram_id: c.id,
                name: aliases.first().cloned().unwrap_or_default(),
                aliases,
                message_count: 0,
            });
            speakers.len() - 1
        });
        speakers[speaker].message_count += 1;
        messages.push(ChatMessage {
            id: c.msg_id,
            reply_to: c.reply_to,
            mentions: c.mentions,
            forwarded: c.forwarded,
            reactors: c.reactors,
            ts: c.ts,
            speaker,
            text: c.text,
        });
    }
    stats.kept = messages.len();

    Ok(Corpus {
        messages,
        speakers,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_quita_datos_personales() {
        assert_eq!(
            clean_text("mira https://example.com/a?b=1 y www.sitio.co ya"),
            "mira [enlace] y [enlace] ya"
        );
        assert_eq!(
            clean_text("escribeme a juan.perez@mail.com"),
            "escribeme a [correo]"
        );
        assert_eq!(clean_text("llamame al 300 123 4567"), "llamame al [tel]");
        assert_eq!(clean_text("+57 (300) 123-4567 ya"), "[tel] ya");
    }

    #[test]
    fn clean_text_conserva_numeros_normales() {
        assert_eq!(
            clean_text("la meet es el 2026-12-19 y mido 1.70"),
            "la meet es el 2026-12-19 y mido 1.70"
        );
        assert_eq!(clean_text("cuesta 50.000 pesos"), "cuesta 50.000 pesos");
    }

    #[test]
    fn clean_text_normaliza_espacios_y_recorta() {
        assert_eq!(clean_text("  hola \n\n  mundo  "), "hola mundo");
        let largo = "a".repeat(MAX_MESSAGE_CHARS + 50);
        assert_eq!(clean_text(&largo).chars().count(), MAX_MESSAGE_CHARS);
    }

    #[test]
    fn solo_marcadores_no_es_contenido() {
        assert!(is_only_placeholders("[enlace]"));
        assert!(is_only_placeholders("[enlace] [tel]"));
        assert!(!is_only_placeholders("mira [enlace]"));
    }

    #[test]
    fn flatten_text_acepta_string_y_lista() {
        let s = serde_json::json!("hola");
        assert_eq!(flatten_text(&s), "hola");
        let l = serde_json::json!(["hola ", {"type": "mention", "text": "@alguien"}, " ok"]);
        assert_eq!(flatten_text(&l), "hola @alguien ok");
        assert_eq!(flatten_text(&serde_json::json!(null)), "");
    }

    #[test]
    fn parse_user_id_solo_usuarios() {
        assert_eq!(parse_user_id("user12345"), Some(12345));
        assert_eq!(parse_user_id("channel99"), None);
        assert_eq!(parse_user_id("userx"), None);
    }

    const EXPORT: &str = r#"{
        "name": "Grupo", "type": "private_supergroup", "id": 1,
        "messages": [
          {"id":1,"type":"service","date":"2026-01-01T10:00:00","text":""},
          {"id":2,"type":"message","date":"2026-01-02T10:00:00","from":"Viejo","from_id":"user1","text":"mensaje muy viejo"},
          {"id":3,"type":"message","date":"2026-11-30T10:00:00","from":"Ana","from_id":"user2","text":"hola a todos"},
          {"id":4,"type":"message","date":"2026-12-01T10:00:00","from":"Ana Nueva","from_id":"user2","text":[{"type":"bold","text":"meet"}," el sabado"]},
          {"id":5,"type":"message","date":"2026-12-01T10:05:00","from":"Robot","from_id":"user3","text":"soy un bot"},
          {"id":6,"type":"message","date":"2026-12-01T10:06:00","from":"Beto","from_id":"user4","text":"https://example.com"},
          {"id":7,"type":"message","date":"2026-12-02T10:00:00","from":"Canal","from_id":"channel5","text":"anuncio"},
          {"id":8,"type":"message","date":"2026-12-03T10:00:00","from":"Beto","from_id":"user4","text":"yo llevo el cafe","photo":"x.jpg"}
        ]
    }"#;

    #[test]
    fn load_corpus_filtra_ventana_bots_y_ruido() {
        let opts = LoadOptions {
            months: 1,
            exclude_names: vec!["robot".to_string()],
            exclude_ids: vec![],
            max_message_chars: MAX_MESSAGE_CHARS,
        };
        let corpus = load_corpus_from(EXPORT.as_bytes(), &opts).unwrap();

        // Fuera: el viejo (>1 mes), el bot, el solo-enlace y el canal.
        assert_eq!(corpus.stats.kept, 3);
        assert_eq!(corpus.stats.excluded, 1);
        let texts: Vec<_> = corpus.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            texts,
            ["hola a todos", "meet el sabado", "yo llevo el cafe"]
        );

        // Ana usó dos nombres: el canónico es el más frecuente (empate: orden alfabético).
        let ana = corpus.speakers.iter().find(|s| s.telegram_id == 2).unwrap();
        assert_eq!(ana.message_count, 2);
        assert_eq!(ana.aliases.len(), 2);
        assert_eq!(ana.name, "Ana");
        assert!(corpus.speakers.iter().all(|s| s.telegram_id != 3));
    }

    #[test]
    fn load_corpus_excluye_por_id() {
        let opts = LoadOptions {
            months: 12,
            exclude_names: vec![],
            exclude_ids: vec![1, 2],
            max_message_chars: MAX_MESSAGE_CHARS,
        };
        let corpus = load_corpus_from(EXPORT.as_bytes(), &opts).unwrap();
        assert!(corpus
            .speakers
            .iter()
            .all(|s| s.telegram_id != 1 && s.telegram_id != 2));
    }

    #[test]
    fn lee_los_fijados_con_encuesta_y_reacciones() {
        let export = r#"{"messages": [
          {"id":1,"type":"message","date":"2026-12-01T10:00:00","from":"Ana","from_id":"user2",
           "text":"","poll":{"question":"Meet?","answers":[{"text":"Si","voters":3}]},
           "reactions":[{"type":"emoji","count":1,"recent":[{"from_id":"user4"}]}]},
          {"id":2,"type":"service","date":"2026-12-01T10:01:00","action":"pin_message","message_id":1}
        ]}"#;
        let pins = load_pins_from(export.as_bytes(), export.as_bytes(), 12, 300).unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].poll.as_deref(), Some("Encuesta: Meet? [Si: 3]"));
        assert_eq!(
            (pins[0].author, pins[0].reactors.clone()),
            (Some(2), vec![4])
        );
    }

    #[test]
    fn load_corpus_rechaza_json_invalido() {
        let opts = LoadOptions {
            months: 6,
            exclude_names: vec![],
            exclude_ids: vec![],
            max_message_chars: MAX_MESSAGE_CHARS,
        };
        assert!(load_corpus_from("[1,2,3]".as_bytes(), &opts).is_err());
    }
}
