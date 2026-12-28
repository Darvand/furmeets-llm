//! Meets (reuniones físicas) y actividades (virtuales) del grupo, sacadas de los mensajes fijados, y
//! cómo participó una persona en cada una.

use chrono::{DateTime, Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    fs::OpenOptions,
    hash::{Hash, Hasher},
    io::Write,
    path::Path,
};

use super::{export::Pinned, ollama::OllamaClient, species::normalize};

/// Mensajes fijados que se le dan al modelo en cada llamada.
const PIN_BATCH: usize = 6;
/// Eventos que se juzgan en cada llamada.
const JUDGE_BATCH: usize = 3;
const PIN_CHARS: usize = 700;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Meet,
    Actividad,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub kind: Kind,
    pub title: String,
    /// Vacía si el anuncio no la dice.
    pub date: Option<NaiveDate>,
    pub time: String,
    pub place: String,
    /// Posiciones en la lista de fijados.
    pub pins: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Found {
    n: usize,
    tipo: String,
    #[serde(default)]
    titulo: String,
    #[serde(default)]
    fecha: String,
    #[serde(default)]
    hora: String,
    #[serde(default)]
    lugar: String,
}

#[derive(Serialize, Deserialize)]
struct CacheLine {
    key: u64,
    found: Vec<Found>,
}

const CATALOG_PROMPT: &str = "\
Recibes mensajes fijados de un grupo de amigos de Medellin, numerados y con su fecha de \
publicacion. Para cada uno di el `tipo`:
- meet: anuncia una reunion FISICA (en una casa, finca, parque, centro comercial, cine...).
- actividad: anuncia algo VIRTUAL (jugar en linea, llamada, dinamica o concurso dentro del chat).
- otro: cualquier cosa que no sea convocar un evento (reglas, ingresos de miembros, avisos).
Para meet y actividad: `titulo` corto, `fecha` del evento en formato AAAA-MM-DD (calculala a partir \
de la fecha de publicacion: 'este viernes', 'manana'), `hora` si la dice y `lugar` (solo el nombre \
del sitio o barrio, NUNCA la direccion). Lo que no diga, dejalo vacio. No inventes.";

fn weekday(date: NaiveDate) -> &'static str {
    [
        "lunes",
        "martes",
        "miercoles",
        "jueves",
        "viernes",
        "sabado",
        "domingo",
    ][date.weekday().num_days_from_monday() as usize]
}

pub fn day_of(ts: i64) -> NaiveDate {
    DateTime::from_timestamp(ts, 0)
        .map(|d| d.date_naive())
        .unwrap_or_default()
}

/// Las direcciones (casas de miembros) no deben acabar en un perfil.
fn safe_place(place: &str) -> String {
    let n = normalize(place);
    let address = place.contains('#')
        || place.chars().filter(char::is_ascii_digit).count() > 3
        || [
            " calle ",
            " carrera ",
            " cra ",
            " cll ",
            " transversal ",
            " diagonal ",
        ]
        .iter()
        .any(|w| n.contains(w));
    if address {
        String::new()
    } else {
        place.trim().chars().take(40).collect()
    }
}

/// "sabado 27 de junio" en el anuncio pesa más que lo que calcule el modelo.
fn written_date(text: &str, published: NaiveDate) -> Option<NaiveDate> {
    const MONTHS: [&str; 12] = [
        "enero",
        "febrero",
        "marzo",
        "abril",
        "mayo",
        "junio",
        "julio",
        "agosto",
        "septiembre",
        "octubre",
        "noviembre",
        "diciembre",
    ];
    let n = normalize(text);
    let words: Vec<&str> = n.split_whitespace().collect();
    words.windows(3).find_map(|w| {
        let day: u32 = w[0].parse().ok()?;
        let month = MONTHS.iter().position(|m| *m == w[2] && w[1] == "de")? as u32 + 1;
        [published.year(), published.year() + 1]
            .into_iter()
            .filter_map(|year| NaiveDate::from_ymd_opt(year, month, day))
            .find(|d| (-2..=120).contains(&(*d - published).num_days()))
    })
}

/// La fecha solo vale si cuadra con la publicación del anuncio.
fn safe_date(date: &str, published: NaiveDate) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d").ok()?;
    let ahead = (date - published).num_days();
    (-2..=120).contains(&ahead).then_some(date)
}

fn title_words(title: &str) -> Vec<String> {
    normalize(title)
        .split_whitespace()
        .filter(|w| w.len() >= 4 && !["meet", "para", "grupo"].contains(w))
        .map(str::to_string)
        .collect()
}

/// Varios fijados (anuncio, cobro, recordatorio) suelen ser del mismo evento.
fn merge_events(events: Vec<Event>) -> Vec<Event> {
    let mut out: Vec<Event> = Vec::new();
    for event in events {
        let words = title_words(&event.title);
        let same = out.iter_mut().find(|e| {
            let shared = title_words(&e.title).iter().any(|w| words.contains(w));
            e.kind == event.kind
                && match (e.date, event.date) {
                    // Dos meets el mismo día son la misma; dos juegos distintos no.
                    (Some(a), Some(b)) => a == b && (e.kind == Kind::Meet || shared),
                    _ => false,
                }
        });
        match same {
            Some(existing) => {
                existing.pins.extend(event.pins);
                if existing.place.is_empty() {
                    existing.place = event.place;
                }
                if existing.time.is_empty() {
                    existing.time = event.time;
                }
            }
            None => out.push(event),
        }
    }
    out.sort_by_key(|e| e.date);
    out
}

/// Clasifica todos los fijados. El resultado sirve para cualquier persona, así que se guarda.
pub async fn catalog(
    client: &OllamaClient,
    pins: &[Pinned],
    cache_path: &Path,
) -> anyhow::Result<Vec<Event>> {
    let cache: HashMap<u64, Vec<Found>> = std::fs::read_to_string(cache_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<CacheLine>(l).ok())
        .map(|l| (l.key, l.found))
        .collect();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(cache_path)?;
    let schema = json!({
        "type": "object", "required": ["mensajes"],
        "properties": { "mensajes": { "type": "array", "items": {
            "type": "object",
            "required": ["n", "tipo", "titulo", "fecha", "hora", "lugar"],
            "properties": {
                "n": { "type": "integer" },
                "tipo": { "type": "string", "enum": ["meet", "actividad", "otro"] },
                "titulo": { "type": "string" }, "fecha": { "type": "string" },
                "hora": { "type": "string" }, "lugar": { "type": "string" }
            }
        }}}
    });
    #[derive(Deserialize)]
    struct Out {
        mensajes: Vec<Found>,
    }

    let mut events = Vec::new();
    let total = pins.len().div_ceil(PIN_BATCH);
    for (b, batch) in pins.chunks(PIN_BATCH).enumerate() {
        let user: String = batch
            .iter()
            .enumerate()
            .map(|(n, p)| {
                let day = day_of(p.ts);
                let text: String = p.text.chars().take(PIN_CHARS).collect();
                format!(
                    "[{n}] publicado {} {day}: {text} {}\n",
                    weekday(day),
                    p.poll.as_deref().unwrap_or_default()
                )
            })
            .collect();
        let mut hasher = DefaultHasher::new();
        (CATALOG_PROMPT, client.model(), &user).hash(&mut hasher);
        let key = hasher.finish();
        let found = match cache.get(&key) {
            Some(done) => done.clone(),
            None => {
                let result = client
                    .chat_json(CATALOG_PROMPT, &user, &schema, 0.1, 2048)
                    .await
                    .and_then(|raw| Ok(serde_json::from_str::<Out>(&raw)?));
                match result {
                    Ok(out) => {
                        let line = CacheLine {
                            key,
                            found: out.mensajes,
                        };
                        writeln!(file, "{}", serde_json::to_string(&line)?)?;
                        line.found
                    }
                    Err(_) => {
                        println!("  lote de fijados {} falló", b + 1);
                        continue;
                    }
                }
            }
        };
        for f in found {
            let kind = match f.tipo.as_str() {
                "meet" => Kind::Meet,
                "actividad" => Kind::Actividad,
                _ => continue,
            };
            let index = b * PIN_BATCH + f.n;
            let Some(pin) = pins.get(index).filter(|_| f.n < batch.len()) else {
                continue;
            };
            if f.titulo.trim().is_empty() {
                continue;
            }
            events.push(Event {
                kind,
                title: f.titulo.trim().chars().take(80).collect(),
                date: written_date(&pin.text, day_of(pin.ts))
                    .or_else(|| safe_date(&f.fecha, day_of(pin.ts))),
                time: f.hora.trim().chars().take(20).collect(),
                place: safe_place(&f.lugar),
                pins: vec![index],
            });
        }
        if (b + 1) % 10 == 0 || b + 1 == total {
            println!("  fijados: lote {}/{total}", b + 1);
        }
    }
    Ok(merge_events(events))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Status {
    #[serde(rename = "organizó")]
    Organized,
    #[serde(rename = "asistió")]
    Attended,
    #[serde(rename = "confirmó")]
    Confirmed,
    #[serde(rename = "solo reaccionó o comentó")]
    Interested,
    #[serde(rename = "no fue")]
    Absent,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Organized => "organizó",
            Status::Attended => "asistió",
            Status::Confirmed => "confirmó",
            Status::Interested => "solo reaccionó o comentó",
            Status::Absent => "no fue",
        }
    }

    /// Cuenta como haber estado.
    pub fn present(self) -> bool {
        matches!(
            self,
            Status::Organized | Status::Attended | Status::Confirmed
        )
    }
}

/// Una línea de la persona (o sobre ella) que puede probar su participación.
#[derive(Debug, Clone)]
pub struct Line {
    pub ts: i64,
    /// Id del mensaje al que responde.
    pub reply_to: Option<i64>,
    pub own: bool,
    pub rendered: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Participation {
    pub event: Event,
    pub status: Status,
    pub reacted: bool,
    /// Frases que lo sustentan.
    pub proof: Vec<String>,
}

struct Candidate {
    event: Event,
    organized: bool,
    reacted: bool,
    lines: Vec<Line>,
}

fn mentions_attendance(text: &str) -> bool {
    let n = normalize(text);
    [
        " meet",
        " llego",
        " llegue",
        " voy a ir",
        " estuve",
        " fui ",
        " asist",
        " parche",
        " pase super",
        " la pase ",
    ]
    .iter()
    .any(|w| n.contains(w))
}

/// Responde al anuncio de ese evento.
fn replies_to(line: &Line, event: &Event, pins: &[Pinned]) -> bool {
    line.reply_to.is_some_and(|r| {
        event
            .pins
            .iter()
            .any(|&i| pins.get(i).is_some_and(|p| p.id == r))
    })
}

fn candidates(events: &[Event], pins: &[Pinned], lines: &[Line], person: i64) -> Vec<Candidate> {
    events
        .iter()
        .filter_map(|event| {
            let own_pins = event.pins.iter().filter_map(|&i| pins.get(i));
            let organized = own_pins.clone().any(|p| p.author == Some(person));
            let reacted = own_pins.clone().any(|p| p.reactors.contains(&person));
            let ids: Vec<i64> = own_pins.map(|p| p.id).collect();
            let mut found: Vec<Line> = lines
                .iter()
                .filter(|l| l.reply_to.is_some_and(|r| ids.contains(&r)))
                .take(8)
                .cloned()
                .collect();
            // Las meets se comentan esos días aunque nadie responda al anuncio.
            if let (Kind::Meet, Some(date)) = (event.kind, event.date) {
                let around: Vec<Line> = lines
                    .iter()
                    .filter(|l| {
                        let delta = (day_of(l.ts) - date).num_days();
                        (-1..=2).contains(&delta)
                            && l.own
                            && mentions_attendance(&l.text)
                            && !found.iter().any(|f| f.ts == l.ts)
                    })
                    .take(8)
                    .cloned()
                    .collect();
                found.extend(around);
            }
            (organized || reacted || !found.is_empty()).then(|| Candidate {
                event: event.clone(),
                organized,
                reacted,
                lines: found,
            })
        })
        .collect()
}

const JUDGE_PROMPT: &str = "\
Decides si PERSONA participo en unos eventos de su grupo de amigos. Por cada evento hay lineas \
numeradas `[n] fecha autor: texto`. `estado`:
- asistio: las lineas muestran que estuvo (lo cuenta, avisa que ya llego, agradece despues).
- confirmo: dijo que iba o pidio cupo, sin prueba de que fue.
- no_fue: dijo que no podia o no iba.
- sin_dato: las lineas no permiten saberlo. Ante la duda, usa sin_dato.
En `ids` pon solo los numeros que lo demuestran.";

#[derive(Debug, Deserialize)]
struct Judged {
    evento: usize,
    estado: String,
    #[serde(default)]
    ids: Vec<usize>,
}

fn says_no(text: &str) -> bool {
    let n = normalize(text);
    [
        " no puedo",
        " no voy",
        " no alcanzo",
        " no podre",
        " no ire",
        " no fui",
        " no pude",
        " no creo que",
        " me toca ",
    ]
    .iter()
    .any(|w| n.contains(w))
}

/// No se cree el veredicto sin una línea que lo sustente; asistir exige una de ese día o posterior.
fn decide(
    state: &str,
    cited: &[&Line],
    date: Option<NaiveDate>,
    organized: bool,
) -> Option<Status> {
    let after = date.is_some_and(|d| cited.iter().any(|l| l.own && day_of(l.ts) >= d));
    let status = match state {
        _ if cited.is_empty() => None,
        "asistio" if after => Some(Status::Attended),
        "asistio" | "confirmo" => Some(Status::Confirmed),
        "no_fue" if cited.iter().any(|l| l.own && says_no(&l.text)) => Some(Status::Absent),
        _ => None,
    };
    match status {
        None if organized => Some(Status::Organized),
        other => other,
    }
}

/// Cómo participó la persona en cada evento en el que hay alguna señal suya.
pub async fn participation(
    client: &OllamaClient,
    events: &[Event],
    pins: &[Pinned],
    lines: &[Line],
    person: i64,
) -> Vec<Participation> {
    let found = candidates(events, pins, lines, person);
    let schema = json!({
        "type": "object", "required": ["eventos"],
        "properties": { "eventos": { "type": "array", "items": {
            "type": "object", "required": ["evento", "estado", "ids"],
            "properties": {
                "evento": { "type": "integer" },
                "estado": { "type": "string",
                    "enum": ["asistio", "confirmo", "no_fue", "sin_dato"] },
                "ids": { "type": "array", "maxItems": 4, "items": { "type": "integer" } }
            }
        }}}
    });
    #[derive(Deserialize)]
    struct Out {
        eventos: Vec<Judged>,
    }

    let mut out = Vec::new();
    for batch in found.chunks(JUDGE_BATCH) {
        let mut all: Vec<&Line> = Vec::new();
        let mut user = String::new();
        for (e, c) in batch.iter().enumerate() {
            if c.lines.is_empty() {
                continue;
            }
            let date = c.event.date.map(|d| d.to_string()).unwrap_or_default();
            user.push_str(&format!("Evento {e}: {} {date}\n", c.event.title));
            for line in &c.lines {
                user.push_str(&format!(
                    "[{}] {} {}\n",
                    all.len(),
                    day_of(line.ts),
                    line.rendered
                ));
                all.push(line);
            }
        }
        let judged: Vec<Judged> = if all.is_empty() {
            Vec::new()
        } else {
            client
                .chat_json(JUDGE_PROMPT, &user, &schema, 0.1, 1024)
                .await
                .and_then(|raw| Ok(serde_json::from_str::<Out>(&raw)?))
                .map(|o| o.eventos)
                .unwrap_or_else(|_| {
                    println!("  no se pudo juzgar un lote de eventos");
                    Vec::new()
                })
        };
        for (e, c) in batch.iter().enumerate() {
            let verdict = judged.iter().find(|j| j.evento == e);
            let cited: Vec<&Line> = verdict
                .into_iter()
                .flat_map(|j| &j.ids)
                .filter_map(|&i| all.get(i).copied())
                // Solo sirven las líneas de ese mismo evento que de verdad hablen de ir.
                .filter(|l| c.lines.iter().any(|x| x.ts == l.ts && x.text == l.text))
                .filter(|l| replies_to(l, &c.event, pins) || mentions_attendance(&l.text))
                .collect();
            let state = verdict.map_or("sin_dato", |v| v.estado.as_str());
            let commented = c.lines.iter().any(|l| replies_to(l, &c.event, pins));
            let status = decide(state, &cited, c.event.date, c.organized)
                .or_else(|| (c.reacted || commented).then_some(Status::Interested));
            if let Some(status) = status {
                out.push(Participation {
                    event: c.event.clone(),
                    status,
                    reacted: c.reacted,
                    proof: cited.iter().map(|l| l.rendered.clone()).collect(),
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(d: &str) -> NaiveDate {
        NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn une_los_fijados_de_la_misma_meet_y_no_guarda_direcciones() {
        let event = |title: &str, pin: usize| Event {
            kind: Kind::Meet,
            title: title.into(),
            date: Some(date("2026-10-31")),
            time: String::new(),
            place: String::new(),
            pins: vec![pin],
        };
        let merged = merge_events(vec![event("Halloween", 0), event("Cuota de la fiesta", 1)]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].pins, [0, 1]);
        assert_eq!(safe_place("Cra 45 # 12-30"), "");
        assert_eq!(safe_place("Fabricato"), "Fabricato");
        assert_eq!(
            written_date("el sábado 27 de junio!", date("2026-06-19")),
            Some(date("2026-06-27"))
        );
        assert_eq!(safe_date("2030-01-01", date("2026-10-01")), None);
    }

    #[test]
    fn asistir_exige_una_prueba_propia_de_ese_dia_o_despues() {
        let line = |day: &str| Line {
            ts: date(day)
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp(),
            reply_to: None,
            own: true,
            rendered: String::new(),
            text: String::new(),
        };
        let day = Some(date("2026-10-31"));
        let before = line("2026-10-20");
        let after = line("2026-11-01");
        assert_eq!(
            decide("asistio", &[&before], day, false),
            Some(Status::Confirmed)
        );
        assert_eq!(
            decide("asistio", &[&after], day, false),
            Some(Status::Attended)
        );
        assert_eq!(decide("asistio", &[], day, false), None);
        assert_eq!(decide("sin_dato", &[], day, true), Some(Status::Organized));
    }
}
