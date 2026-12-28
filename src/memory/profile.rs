//! `furry-medellin-bot perfil`: perfil y fursona de UNA persona, con todo su historial.
//!
//! A diferencia de `import-history` (que resume el grupo entero por tramos), aquí solo se leen los
//! mensajes de la persona, las respuestas que le hicieron y las menciones a ella. Todo se procesa
//! con un Ollama local y por pantalla no se imprime contenido del chat.

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet},
    fs::OpenOptions,
    hash::{Hash, Hasher},
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

use super::{
    chunk::prompt_name,
    events::{self, day_of, Kind, Participation},
    export::{load_corpus, load_pins, ChatMessage, Corpus, LoadOptions, Pinned, Speaker},
    extract::{is_filler, is_off_limits_joke, is_sensitive, strip_sensitive_sentences},
    ollama::{OllamaClient, DEFAULT_BASE_URL, DEFAULT_MODEL},
    reduce::{trim_words, MemoryFile},
    social::{self, Contradiction, Relationship},
    species::{
        is_self_declaration, mentions_fursona, normalize, parent, species_in, species_in_name,
    },
    write_atomic,
};

/// Las presentaciones y fichas de fursona suelen ser largas.
const MESSAGE_CHARS: usize = 1200;
const CHUNK_CHARS: usize = 9_000;
const EVIDENCE_CHARS: usize = 11_000;
const QUOTE_CHARS: usize = 120;
const CHUNK_OUTPUT_TOKENS: u32 = 2048;
const FINAL_OUTPUT_TOKENS: u32 = 1500;
const PROFILE_MAX_WORDS: usize = 200;
/// Sube cuando cambian los prompts o el formato de los tramos (invalida la caché).
const PROMPT_VERSION: u32 = 5;
/// Observaciones que se le dan al modelo en cada llamada de agrupado.
const GROUP_BATCH: usize = 60;
/// Con al menos estos tramos, algo visto en uno solo se considera anecdótico.
const MIN_BLOCKS_TO_REQUIRE_REPEAT: usize = 5;
/// Máximo de datos por categoría en la redacción final.
const TOP_PER_CATEGORY: usize = 8;
/// Datos que se le dan al modelo para buscar contradicciones.
const CONTRADICTION_FACTS: usize = 70;

pub const HELP: &str = "\
Uso: furry-medellin-bot perfil --input <result.json> --persona <nombre|id> [opciones]

Genera el perfil y la fursona de una sola persona con un Ollama local.

Opciones:
  --input <ruta>           Export de Telegram (obligatorio)
  --persona <texto|id>     Nombre (o parte) o id de Telegram
  --listar                 Lista los miembros con su id y cantidad de mensajes
  --personas <ruta>        Nombres y apodos corregidos (import/personas.json si existe)
  --alias <apodo>          Otra forma en que le dicen, o su @usuario (repetible)
  --especie <especie>      Especie que ya sabes que es correcta; no se adivina
  --nota <texto>           Dato que ya sabes de la persona (repetible)
  --months <n>             Meses hacia atrás (12)
  --max-tramos <n>         Máximo de tramos a leer, repartidos en el periodo (50)
  --model <nombre>         Modelo de Ollama (qwen3:8b)
  --ollama-url <url>       Servidor de Ollama local (http://localhost:11434)
  --exclude-id <id>        Excluye una cuenta, p. ej. un bot (repetible)
  --out <carpeta>          Salida (import/perfiles)
  --memory <memory.json>   Además escribe el perfil en ese memory.json (deja copia .bak)
  --dry-run                Solo cuenta mensajes y pruebas; no llama a Ollama
  -h, --help               Esta ayuda
";

#[derive(Debug, Clone, Default)]
struct Args {
    input: PathBuf,
    person: Option<String>,
    list: bool,
    aliases: Vec<String>,
    species: Option<String>,
    notes: Vec<String>,
    months: u32,
    max_chunks: usize,
    model: String,
    ollama_url: String,
    exclude_ids: Vec<i64>,
    out: PathBuf,
    memory: Option<PathBuf>,
    people: Option<PathBuf>,
    dry_run: bool,
}

fn parse_args(raw: &[String]) -> anyhow::Result<Option<Args>> {
    let mut args = Args {
        months: 12,
        max_chunks: 50,
        model: DEFAULT_MODEL.to_string(),
        ollama_url: DEFAULT_BASE_URL.to_string(),
        out: PathBuf::from("import/perfiles"),
        ..Args::default()
    };
    let mut input = None;
    let mut it = raw.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .with_context(|| format!("{flag} necesita un valor"))
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(None),
            "--input" => input = Some(PathBuf::from(value()?)),
            "--persona" => args.person = Some(value()?),
            "--listar" => args.list = true,
            "--alias" => args.aliases.push(value()?),
            "--especie" => args.species = Some(value()?),
            "--nota" => args.notes.push(value()?),
            "--months" => args.months = value()?.parse().context("--months inválido")?,
            "--max-tramos" => {
                args.max_chunks = value()?.parse().context("--max-tramos inválido")?
            }
            "--model" => args.model = value()?,
            "--ollama-url" => args.ollama_url = value()?,
            "--exclude-id" => args
                .exclude_ids
                .push(value()?.parse().context("--exclude-id inválido")?),
            "--out" => args.out = PathBuf::from(value()?),
            "--personas" => args.people = Some(PathBuf::from(value()?)),
            "--memory" => args.memory = Some(PathBuf::from(value()?)),
            "--dry-run" => args.dry_run = true,
            other => bail!("opción desconocida: {other} (usa perfil --help)"),
        }
    }
    args.input = input.context("falta --input <result.json> (usa perfil --help)")?;
    if args.months == 0 || args.max_chunks == 0 {
        bail!("--months y --max-tramos deben ser mayores que 0");
    }
    if !args.list && args.person.is_none() {
        bail!("falta --persona <nombre|id> (o --listar)");
    }
    Ok(Some(args))
}

/// Corrección manual de una cuenta: el export usa los nombres de contacto de quien lo exportó.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Person {
    #[serde(default)]
    pub(super) nombre: Option<String>,
    #[serde(default)]
    pub(super) alias: Vec<String>,
    #[serde(default)]
    especie: Option<String>,
    /// Apodos o chistes confirmados a mano: entran siempre al perfil.
    #[serde(default)]
    apodos: Vec<String>,
}

const DEFAULT_PEOPLE: &str = "import/personas.json";

/// `{ "<id de Telegram>": { "nombre": ..., "alias": [...], "especie": ... } }`
pub(super) fn load_people(path: Option<&Path>) -> anyhow::Result<HashMap<i64, Person>> {
    let path = match path {
        Some(p) => p,
        None if Path::new(DEFAULT_PEOPLE).exists() => Path::new(DEFAULT_PEOPLE),
        None => return Ok(HashMap::new()),
    };
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("no se pudo leer {}", path.display()))?;
    let people: HashMap<String, Person> = serde_json::from_str(&raw)
        .with_context(|| format!("{} no tiene el formato esperado", path.display()))?;
    people
        .into_iter()
        .map(|(id, person)| {
            let id = id
                .parse()
                .with_context(|| format!("id inválido en {}: {id}", path.display()))?;
            Ok((id, person))
        })
        .collect()
}

/// El nombre corregido pasa a ser el que se muestra; el viejo sigue sirviendo para buscar.
fn apply_people(speakers: &mut [Speaker], people: &HashMap<i64, Person>) {
    for s in speakers {
        let Some(person) = people.get(&s.telegram_id) else {
            continue;
        };
        if let Some(name) = &person.nombre {
            s.name = name.clone();
            s.aliases.insert(0, name.clone());
        }
        s.aliases.extend(person.alias.iter().cloned());
    }
}

/// Índice del único hablante que coincide: por id, nombre exacto o parte del nombre.
fn find_person(speakers: &[Speaker], query: &str) -> anyhow::Result<usize> {
    if let Ok(id) = query.parse::<i64>() {
        if let Some(i) = speakers.iter().position(|s| s.telegram_id == id) {
            return Ok(i);
        }
    }
    let wanted = normalize(query);
    let by = |test: &dyn Fn(&str) -> bool| -> Vec<usize> {
        (0..speakers.len())
            .filter(|&i| speakers[i].aliases.iter().any(|a| test(&normalize(a))))
            .collect()
    };
    let mut found = by(&|a| a == wanted);
    if found.is_empty() {
        found = by(&|a| a.contains(wanted.trim()));
    }
    match found.as_slice() {
        [one] => Ok(*one),
        [] => bail!("nadie se llama así; usa --listar"),
        many => {
            let options: Vec<String> = many
                .iter()
                .map(|&i| {
                    let s = &speakers[i];
                    format!(
                        "  {} {} ({} mensajes)",
                        s.telegram_id, s.name, s.message_count
                    )
                })
                .collect();
            bail!(
                "hay varias personas; repite con --persona <id>:\n{}",
                options.join("\n")
            )
        }
    }
}

/// Formas de nombrar a la persona: sus nombres, el primer nombre si no es ambiguo y los `--alias`.
fn person_keys(speakers: &[Speaker], target: usize, extra: &[String]) -> Vec<String> {
    let mut keys: HashSet<String> = HashSet::new();
    for alias in &speakers[target].aliases {
        let clean = prompt_name(alias);
        if clean == "miembro" {
            continue;
        }
        keys.insert(normalize(&clean));
        if let Some(first) = clean.split_whitespace().next() {
            let key = normalize(first);
            let shared = speakers
                .iter()
                .enumerate()
                .any(|(i, s)| i != target && s.aliases.iter().any(|a| normalize(a).contains(&key)));
            if first.chars().count() >= 4 && !shared && species_in(first).is_empty() {
                keys.insert(key);
            }
        }
    }
    keys.extend(extra.iter().map(|a| normalize(a)));
    keys.retain(|k| k.trim().chars().count() >= 3);
    keys.into_iter().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relation {
    Own,
    ReplyToThem,
    AboutThem,
}

/// Un mensaje que tiene que ver con la persona.
struct Item<'a> {
    msg: &'a ChatMessage,
    relation: Relation,
    parent: Option<&'a ChatMessage>,
}

fn relevant_items<'a>(
    messages: &'a [ChatMessage],
    speakers: &[Speaker],
    target: usize,
    keys: &[String],
) -> Vec<Item<'a>> {
    let by_id: HashMap<i64, &ChatMessage> = messages.iter().map(|m| (m.id, m)).collect();
    let target_id = speakers[target].telegram_id;
    messages
        .iter()
        .filter(|m| !m.forwarded)
        .filter_map(|msg| {
            let parent = msg.reply_to.and_then(|id| by_id.get(&id).copied());
            let relation = if msg.speaker == target {
                Relation::Own
            } else if parent.is_some_and(|p| p.speaker == target) {
                Relation::ReplyToThem
            } else if msg.mentions.contains(&target_id) || {
                let text = normalize(&msg.text);
                keys.iter().any(|k| text.contains(k.as_str()))
            } {
                Relation::AboutThem
            } else {
                return None;
            };
            Some(Item {
                msg,
                relation,
                parent,
            })
        })
        .collect()
}

fn short(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// `PERSONA` marca a quien se está perfilando, para que el modelo no confunda autores.
fn render(item: &Item, speakers: &[Speaker], target: usize) -> String {
    let name = |i: usize| {
        if i == target {
            "PERSONA".to_string()
        } else {
            prompt_name(&speakers[i].name)
        }
    };
    let author = name(item.msg.speaker);
    let quote = item.parent.map(|p| {
        format!(
            " (responde a {}: «{}»)",
            name(p.speaker),
            short(&p.text, QUOTE_CHARS)
        )
    });
    let about = if item.relation == Relation::AboutThem {
        " (habla de PERSONA)"
    } else {
        ""
    };
    format!(
        "{author}{about}{}: {}",
        quote.unwrap_or_default(),
        item.msg.text
    )
}

fn date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Pruebas de especie
// ---------------------------------------------------------------------------------------------

#[derive(Default, Clone)]
struct SpeciesScore {
    declarations: HashSet<String>,
    own_days: HashSet<String>,
    other_days: HashSet<String>,
    other_authors: HashSet<usize>,
    in_name: bool,
}

impl SpeciesScore {
    /// Se cuentan días y personas distintas para que un día de molestar no pese demasiado.
    fn score(&self) -> usize {
        self.declarations.len() * 10
            + self.own_days.len() * 2
            + self.other_authors.len() * 2
            + self.other_days.len()
            + usize::from(self.in_name) * 8
    }
}

struct Evidence {
    /// Posiciones en `items`.
    lines: Vec<usize>,
    ranking: Vec<(&'static str, SpeciesScore)>,
}

/// Reparte hasta `max` elementos a lo largo de toda la lista (no solo los primeros).
fn spread<T: Clone>(list: &[T], max: usize) -> Vec<T> {
    if list.len() <= max {
        return list.to_vec();
    }
    (0..max)
        .map(|i| list[i * list.len() / max].clone())
        .collect()
}

fn species_evidence(items: &[Item], speaker: &Speaker) -> Evidence {
    let mut scores: BTreeMap<&'static str, SpeciesScore> = BTreeMap::new();
    for alias in &speaker.aliases {
        for s in species_in_name(alias) {
            scores.entry(s).or_default().in_name = true;
        }
    }

    let mut declarations = Vec::new();
    let mut fursona_talk = Vec::new();
    let mut own_by: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut other_by: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, item) in items.iter().enumerate() {
        let text = &item.msg.text;
        let own = item.relation == Relation::Own;
        let declared = own && is_self_declaration(text);
        if declared {
            declarations.push(i);
        } else if mentions_fursona(text) {
            fursona_talk.push(i);
        }
        for s in species_in(text) {
            let score = scores.entry(s).or_default();
            let day = date(item.msg.ts);
            if declared {
                score.declarations.insert(day.clone());
            }
            if own {
                score.own_days.insert(day);
                own_by.entry(s).or_default().push(i);
            } else {
                score.other_days.insert(day);
                score.other_authors.insert(item.msg.speaker);
                other_by.entry(s).or_default().push(i);
            }
        }
    }

    // "soy un ave" también cuenta para "cuervo" si hay señales propias de cuervo.
    let children: Vec<&'static str> = scores
        .iter()
        .filter(|(species, s)| {
            parent(species).is_some()
                && (s.in_name || s.own_days.len() + s.other_authors.len() >= 2)
        })
        .map(|(species, _)| *species)
        .collect();
    let mut strongest: HashMap<&str, (&'static str, usize)> = HashMap::new();
    for child in children {
        let Some(general) = parent(child) else {
            continue;
        };
        let weight = scores[child].score();
        let best = strongest.entry(general).or_insert((child, weight));
        if weight > best.1 {
            *best = (child, weight);
        }
    }
    let mut absorbed = HashSet::new();
    for (child, _) in strongest.values() {
        let Some(general) = parent(child) else {
            continue;
        };
        let Some(from) = scores.get(general).cloned() else {
            continue;
        };
        if let Some(to) = scores.get_mut(child) {
            to.declarations.extend(from.declarations);
            to.own_days.extend(from.own_days);
            to.other_days.extend(from.other_days);
            to.other_authors.extend(from.other_authors);
            to.in_name |= from.in_name;
        }
        for by in [&mut own_by, &mut other_by] {
            let lines = by.get(general).cloned().unwrap_or_default();
            by.entry(child).or_default().extend(lines);
        }
        absorbed.insert(general);
    }
    scores.retain(|species, _| !absorbed.contains(species));

    let mut ranking: Vec<(&'static str, SpeciesScore)> = scores.into_iter().collect();
    ranking.sort_by_key(|(_, s)| std::cmp::Reverse(s.score()));
    ranking.truncate(6);

    // En orden de valor: si no cabe todo, se cae lo último.
    let mut lines = spread(&declarations, 30);
    lines.extend(spread(&fursona_talk, 20));
    for (species, _) in &ranking {
        for by in [&own_by, &other_by] {
            let mut of_species = by.get(species).cloned().unwrap_or_default();
            of_species.sort_unstable();
            lines.extend(spread(&of_species, 8));
        }
    }
    let mut seen = HashSet::new();
    lines.retain(|i| seen.insert(*i));
    Evidence { lines, ranking }
}

// ---------------------------------------------------------------------------------------------
// Observaciones por tramo
// ---------------------------------------------------------------------------------------------

const CATEGORIES: [&str; 6] = [
    "gustos",
    "vida",
    "personalidad",
    "chiste_interno",
    "apodo",
    "actividad",
];

const CHUNK_PROMPT: &str = "\
Lees mensajes de un chat de amigos de la comunidad furry de Medellin (espanol colombiano, mucha \
jerga). Todos son furros: cada quien es un animal antropomorfo (su fursona) y nunca un humano. \
Que hablen como animales, con cuerpo humanoide, es lo normal y no hace falta decirlo. Todo gira \
alrededor de una persona marcada como PERSONA; arriba se dicen sus nombres, y cuando otros usen \
esos nombres se refieren a PERSONA. Cada linea es `[n] autor: texto`. \
Lineas de PERSONA son suyas; las demas son respuestas que le hacen o menciones de ella.

Este grupo se molesta muchisimo entre si: apodos ofensivos, acusaciones absurdas, insultos \
carinosos, exageraciones y chistes que se repiten. NADA de eso es un hecho. Si algo suena a burla, \
registralo como `chiste_interno` (\"le molestan con ...\"), nunca como rasgo real. Que alguien le \
diga algo a PERSONA no lo vuelve cierto, sobre todo si PERSONA lo niega o se rie.

Saca observaciones concretas sobre PERSONA, solo de estas lineas:
- gustos: aficiones, juegos, musica, comida.
- vida: estudios, trabajo, ciudad, edad.
- personalidad: como se comporta con los demas miembros, segun lo que hace.
- chiste_interno: con que la molestan o que chiste se repite con ella. Escribe siempre entre \
comillas simples el apodo o la palabra exacta del chat (ej: le dicen 'panadero'). Sin esa \
palabra, no lo anotes.
- apodo: palabra con la que OTROS se refieren a PERSONA (no su nombre). Escribela entre comillas \
simples tal como sale en el chat (ej: le dicen 'jefe').
- actividad: algo VIRTUAL que PERSONA hizo con el grupo (jugar juntos, llamada, ver algo, \
dinamica), diciendo que fue. Las reuniones en persona no van aqui.

En gustos anota lo que PERSONA opina; lo que otros dicen que le gusta solo si ella no lo niega.

Nada generico: 'le hacen bromas' o 'vive en Medellin' no sirven. La especie y el aspecto de su fursona se analizan aparte: no \
los anotes.

Cada observacion: frase corta con tus palabras y en `ids` los numeros [n] que la demuestran. No \
atribuyas a PERSONA lo que otro dice de si mismo. Fuera de `chiste_interno` y `apodo`, no registres salud, \
orientacion, drogas, dinero ni delitos: en este grupo casi siempre son chiste. En esos dos \
si puedes, redactado como burla. Nunca registres nada sobre sexo, suicidio, autolesion ni \
depresion. Cada chiste debe usar las palabras del chat. Si no hay nada claro, lista vacia.";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawObservation {
    categoria: String,
    dato: String,
    #[serde(default)]
    ids: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Observation {
    category: String,
    text: String,
    /// Al menos una de las líneas que la sustentan la escribió la persona.
    own: bool,
    /// Cuántas líneas la sustentan.
    #[serde(default)]
    lines: usize,
    /// Fecha del primer mensaje que la sustenta.
    #[serde(default)]
    date: String,
}

/// Burlas y apodos: los ponen los demás y admiten temas delicados.
fn is_joke(category: &str) -> bool {
    matches!(category, "chiste_interno" | "apodo")
}

fn observation_schema() -> Value {
    json!({
        "type": "object",
        "required": ["observaciones"],
        "properties": { "observaciones": {
            "type": "array",
            "maxItems": 12,
            "items": {
                "type": "object",
                "required": ["categoria", "dato", "ids"],
                "properties": {
                    "categoria": { "type": "string", "enum": CATEGORIES },
                    "dato": { "type": "string" },
                    "ids": { "type": "array", "maxItems": 4, "items": { "type": "integer" } }
                }
            }
        }}
    })
}

/// Nada de tratar a nadie como humano: es un grupo furry.
fn is_human_talk(text: &str) -> bool {
    let n = normalize(text);
    [" human", " antropomorf"].iter().any(|w| n.contains(w))
}

/// Un tramo: el texto para el modelo y, por cada `[n]`, si la línea es de la persona.
struct Block {
    text: String,
    own: Vec<bool>,
    dates: Vec<String>,
}

fn build_blocks(items: &[Item], speakers: &[Speaker], target: usize) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut block = Block {
        text: String::new(),
        own: Vec::new(),
        dates: Vec::new(),
    };
    for item in items {
        // Los "jaja" y "si" no dicen nada, salvo que nombren una especie.
        if item.msg.text.split_whitespace().count() < 3 && species_in(&item.msg.text).is_empty() {
            continue;
        }
        let line = render(item, speakers, target);
        if !block.own.is_empty() && block.text.chars().count() + line.chars().count() > CHUNK_CHARS
        {
            blocks.push(std::mem::replace(
                &mut block,
                Block {
                    text: String::new(),
                    own: Vec::new(),
                    dates: Vec::new(),
                },
            ));
        }
        block
            .text
            .push_str(&format!("[{}] {line}\n", block.own.len()));
        block.own.push(item.relation == Relation::Own);
        block.dates.push(date(item.msg.ts));
    }
    if !block.own.is_empty() {
        blocks.push(block);
    }
    blocks
}

/// Un chiste o un apodo deben citar una palabra del chat.
fn is_concrete(category: &str, text: &str, chat: &str) -> bool {
    if normalize(text).contains(" vive en medellin ") {
        return false;
    }
    if !is_joke(category) {
        return true;
    }
    let chat = normalize(chat);
    text.split(['\'', '"', '«', '»', '‘', '’', '“', '”'])
        .skip(1)
        .step_by(2)
        .map(normalize)
        .any(|quoted| quoted.trim().len() >= 3 && chat.contains(quoted.as_str()))
}

fn validate(raw: Vec<RawObservation>, block: &Block) -> Vec<Observation> {
    raw.into_iter()
        .filter(|o| {
            CATEGORIES.contains(&o.categoria.as_str())
                && !o.dato.trim().is_empty()
                && if is_joke(&o.categoria) {
                    !is_off_limits_joke(&o.dato)
                } else {
                    !is_sensitive(&o.dato)
                }
                && !is_filler(&o.dato)
                && !is_human_talk(&o.dato)
                && is_concrete(&o.categoria, &o.dato, &block.text)
                // Sin una línea real que la sustente, se considera inventada.
                && o.ids.iter().any(|&i| i < block.own.len())
        })
        .map(|o| Observation {
            own: o.ids.iter().any(|&i| block.own.get(i) == Some(&true)),
            date: o
                .ids
                .iter()
                .filter_map(|&i| block.dates.get(i))
                .min()
                .cloned()
                .unwrap_or_default(),
            text: short(o.dato.trim(), 200),
            category: o.categoria,
            lines: o
                .ids
                .iter()
                .filter(|&&i| i < block.own.len())
                .collect::<HashSet<_>>()
                .len(),
        })
        .collect()
}

#[derive(Debug, Clone)]
struct Merged {
    obs: Observation,
    words: HashSet<String>,
    /// Tramos distintos donde se vio.
    blocks: HashSet<usize>,
}

fn words(text: &str) -> HashSet<String> {
    normalize(text)
        .split_whitespace()
        .filter(|w| w.len() >= 3 && *w != "persona")
        .map(str::to_string)
        .collect()
}

fn absorb(target: &mut Merged, other: &Merged) {
    target.obs.own |= other.obs.own;
    target.obs.lines += other.obs.lines;
    target.blocks.extend(&other.blocks);
}

/// Lo que la persona dice de sí misma pesa más que lo que dicen otros; en los chistes es al revés.
fn weight(m: &Merged) -> usize {
    let factor = match (is_joke(&m.obs.category), m.obs.own) {
        (false, true) => 3,
        (true, false) => 2,
        _ => 1,
    };
    m.blocks.len() * factor
}

fn by_weight(m: &Merged) -> std::cmp::Reverse<(usize, usize)> {
    std::cmp::Reverse((weight(m), m.obs.lines))
}

/// Primera pasada barata: junta las que dicen casi lo mismo con las mismas palabras.
fn merge(per_block: Vec<Vec<Observation>>) -> Vec<Merged> {
    let mut merged: Vec<Merged> = Vec::new();
    for (block, observations) in per_block.into_iter().enumerate() {
        for obs in observations {
            let key = words(&obs.text);
            let new = Merged {
                obs,
                words: key,
                blocks: HashSet::from([block]),
            };
            let similar = merged.iter_mut().find(|m| {
                let inter = m.words.intersection(&new.words).count();
                let union = m.words.len() + new.words.len() - inter;
                m.obs.category == new.obs.category && union > 0 && inter * 2 >= union
            });
            match similar {
                Some(existing) => absorb(existing, &new),
                None => merged.push(new),
            }
        }
    }
    merged.sort_by_key(by_weight);
    merged
}

const GROUP_PROMPT: &str = "\
Recibes observaciones numeradas sobre una misma persona, todas de la misma categoria, sacadas de \
distintos momentos del ano. Junta las que hablan de lo mismo aunque usen otras palabras. Si dos se \
contradicen, dejalas en grupos separados. No generalices: conserva nombres de personas, juegos y apodos \
entre comillas, y no juntes apodos o personas distintas. Cada grupo: una frase corta y concreta \
en `dato` y en `ids` los numeros que junta. No inventes nada que no este en las observaciones.";

#[derive(Deserialize)]
struct Group {
    dato: String,
    #[serde(default)]
    ids: Vec<usize>,
}

fn group_schema() -> Value {
    json!({
        "type": "object",
        "required": ["grupos"],
        "properties": { "grupos": {
            "type": "array",
            "maxItems": 20,
            "items": {
                "type": "object",
                "required": ["dato", "ids"],
                "properties": {
                    "dato": { "type": "string" },
                    "ids": { "type": "array", "items": { "type": "integer" } }
                }
            }
        }}
    })
}

/// Aplica los grupos del modelo. Lo que no agrupe queda como estaba.
fn apply_groups(batch: &[Merged], groups: Vec<Group>) -> Vec<Merged> {
    let mut used = HashSet::new();
    let mut out = Vec::new();
    for group in groups {
        let ids: Vec<usize> = group
            .ids
            .into_iter()
            .filter(|&i| i < batch.len() && used.insert(i))
            .collect();
        let Some((&first, rest)) = ids.split_first() else {
            continue;
        };
        let mut merged = batch[first].clone();
        for &i in rest {
            absorb(&mut merged, &batch[i]);
        }
        let text = group.dato.trim();
        if !rest.is_empty() && !text.is_empty() && !is_human_talk(text) {
            merged.obs.text = short(text, 200);
        }
        out.push(merged);
    }
    out.extend(
        batch
            .iter()
            .enumerate()
            .filter(|(i, _)| !used.contains(i))
            .map(|(_, m)| m.clone()),
    );
    out
}

async fn group_batch(client: &OllamaClient, batch: &[Merged]) -> anyhow::Result<Vec<Merged>> {
    #[derive(Deserialize)]
    struct Out {
        grupos: Vec<Group>,
    }
    let list: String = batch
        .iter()
        .enumerate()
        .map(|(i, m)| format!("{i}. ({}) {}\n", m.blocks.len(), m.obs.text))
        .collect();
    let user = format!("Categoria: {}\n{list}", batch[0].obs.category);
    let raw = client
        .chat_json(
            GROUP_PROMPT,
            &user,
            &group_schema(),
            0.1,
            CHUNK_OUTPUT_TOKENS,
        )
        .await?;
    let out: Out = serde_json::from_str(&raw)?;
    Ok(apply_groups(batch, out.grupos))
}

/// Agrupa con el modelo, categoría por categoría: por lotes y luego una pasada sobre lo más visto.
async fn group(client: &OllamaClient, merged: Vec<Merged>) -> Vec<Merged> {
    let mut result = Vec::new();
    for category in CATEGORIES {
        let items: Vec<Merged> = merged
            .iter()
            .filter(|m| m.obs.category == category)
            .cloned()
            .collect();
        // Agrupar actividades las volvería genéricas.
        if category == "actividad" {
            result.extend(items);
            continue;
        }
        let mut grouped = Vec::new();
        for batch in items.chunks(GROUP_BATCH) {
            match group_batch(client, batch).await {
                Ok(out) => grouped.extend(out),
                Err(_) => {
                    println!("  no se pudo agrupar un lote de {category}");
                    grouped.extend_from_slice(batch);
                }
            }
        }
        grouped.sort_by_key(by_weight);
        if items.len() > GROUP_BATCH {
            let top = grouped.len().min(GROUP_BATCH);
            if let Ok(mut out) = group_batch(client, &grouped[..top]).await {
                out.extend_from_slice(&grouped[top..]);
                out.sort_by_key(by_weight);
                grouped = out;
            }
        }
        result.extend(grouped);
    }
    result
}

/// Se queda con lo repetido; con poco historial, también con lo que la persona muestra una vez.
/// Devuelve lo más visto de cada categoría.
fn select(grouped: Vec<Merged>, total_blocks: usize) -> Vec<Merged> {
    let mut kept: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Merged> = grouped
        .into_iter()
        .filter(|m| {
            m.blocks.len() >= 2
                || (m.obs.category == "actividad" && m.obs.own)
                || (total_blocks < MIN_BLOCKS_TO_REQUIRE_REPEAT
                    && if is_joke(&m.obs.category) {
                        m.obs.lines >= 2
                    } else {
                        m.obs.own
                    })
        })
        .collect();
    out.sort_by_key(by_weight);
    out.retain(|m| {
        let count = kept.entry(m.obs.category.clone()).or_default();
        *count += 1;
        *count <= TOP_PER_CATEGORY
    });
    out
}

fn observation_line(m: &Merged) -> String {
    format!(
        "- [{}] {} (tramos: {}, {})",
        m.obs.category,
        m.obs.text,
        m.blocks.len(),
        if m.obs.own {
            "lo muestra la persona"
        } else {
            "solo lo dicen otros"
        }
    )
}

#[derive(Serialize, Deserialize)]
struct CacheLine {
    key: u64,
    observations: Vec<Observation>,
}

async fn observe(
    client: &OllamaClient,
    header: &str,
    blocks: &[Block],
    cache_path: &Path,
) -> anyhow::Result<Vec<Vec<Observation>>> {
    let cache: HashMap<u64, Vec<Observation>> = std::fs::read_to_string(cache_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<CacheLine>(l).ok())
        .map(|l| (l.key, l.observations))
        .collect();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(cache_path)?;
    let schema = observation_schema();
    let started = Instant::now();
    let mut all = Vec::new();

    for (n, block) in blocks.iter().enumerate() {
        let mut hasher = DefaultHasher::new();
        (PROMPT_VERSION, client.model(), header, &block.text).hash(&mut hasher);
        let key = hasher.finish();
        if let Some(done) = cache.get(&key) {
            all.push(done.clone());
            continue;
        }
        #[derive(Deserialize)]
        struct Out {
            observaciones: Vec<RawObservation>,
        }
        let result = client
            .chat_json(
                CHUNK_PROMPT,
                &format!("{header}{}", block.text),
                &schema,
                0.2,
                CHUNK_OUTPUT_TOKENS,
            )
            .await
            .and_then(|raw| Ok(serde_json::from_str::<Out>(&raw)?));
        match result {
            Ok(out) => {
                let observations = validate(out.observaciones, block);
                writeln!(
                    file,
                    "{}",
                    serde_json::to_string(&CacheLine {
                        key,
                        observations: observations.clone()
                    })?
                )?;
                all.push(observations);
            }
            // Sin contenido del chat: solo el número de tramo.
            Err(_) => println!(
                "  tramo {} falló; se reintenta si repites el comando",
                n + 1
            ),
        }
        let done = n + 1;
        if done % 5 == 0 || done == blocks.len() {
            println!(
                "  tramo {done}/{} · {} s",
                blocks.len(),
                started.elapsed().as_secs()
            );
        }
    }
    Ok(all)
}

// ---------------------------------------------------------------------------------------------
// Veredicto de especie y redacción final
// ---------------------------------------------------------------------------------------------

const SPECIES_PROMPT: &str = "\
Determinas la fursona (personaje animal) de una persona de un grupo de amigos furros, marcada como \
PERSONA. La especie es lo mas importante y no puede quedar mal. Todos son animales antropomorfos: \
la especie nunca es humano ni humanoide. Responde la especie mas especifica que las lineas \
demuestren (cuervo y no solo ave, husky y no solo perro); si PERSONA dice la general (ave, \
pajaro), eso apoya a la especifica.

Reglas, de mayor a menor peso:
1. Lo que PERSONA dice de si misma en serio (\"soy un ...\", \"mi fursona es ...\", habla de su \
fursuit, su cola, su ref).
2. Lo que varias personas distintas dan por hecho sobre su personaje, sin que PERSONA lo niegue.
3. Emojis o palabras en su nombre.
NO son pruebas: insultos (perro, sapo, rata, mico, pato, cerdo son groserias o burlas comunes), \
apodos en broma, hablar de la fursona de otro, de mascotas reales o de animales en general.
Puede ser un hibrido o una especie inventada (protogen, sergal...). Si las pruebas no alcanzan, \
responde especie \"desconocida\": es mucho mejor que adivinar.
En `evidencia` pon solo los numeros [n] que de verdad demuestran la especie elegida. En `rasgos` \
solo la apariencia del personaje (colores, pelaje, ojos, marcas, accesorios) que aparezca en las \
lineas; nunca aficiones ni la especie. `nombre_fursona` vacio si no se \
dice.";

#[derive(Debug, Clone, Default, Deserialize)]
struct Verdict {
    especie: String,
    #[serde(default)]
    confianza: String,
    #[serde(default)]
    nombre_fursona: String,
    #[serde(default)]
    rasgos: Vec<String>,
    #[serde(default)]
    evidencia: Vec<usize>,
    #[serde(default)]
    explicacion: String,
}

fn verdict_schema() -> Value {
    json!({
        "type": "object",
        "required": ["explicacion", "evidencia", "especie", "confianza", "nombre_fursona", "rasgos"],
        "properties": {
            "explicacion": { "type": "string" },
            "evidencia": { "type": "array", "maxItems": 8, "items": { "type": "integer" } },
            "especie": { "type": "string" },
            "confianza": { "type": "string", "enum": ["alta", "media", "baja"] },
            "nombre_fursona": { "type": "string" },
            "rasgos": { "type": "array", "maxItems": 6, "items": { "type": "string" } }
        }
    })
}

/// No se cree la confianza del modelo: se limita según las pruebas que citó.
/// `cited` son los textos citados que existen, y si cada uno es una declaración propia.
fn calibrate(mut verdict: Verdict, cited: &[(&str, bool)], name_hints: &[&str]) -> Verdict {
    if is_human_talk(&verdict.especie) && species_in(&verdict.especie).is_empty() {
        verdict.especie.clear();
    }
    let species = species_in(&verdict.especie);
    let in_name = species.iter().any(|s| name_hints.contains(s));
    if verdict.especie.trim().is_empty() || (cited.is_empty() && !in_name) {
        verdict.especie = "desconocida".into();
        verdict.confianza = "baja".into();
        return verdict;
    }
    // Una especie inventada no está en la lista: basta con que la cita sea una declaración.
    let supports = |text: &str| {
        species.is_empty()
            || species_in(text)
                .iter()
                .any(|s| species.contains(s) || species.iter().any(|c| parent(c) == Some(*s)))
            || normalize(text).contains(normalize(&verdict.especie).as_str())
    };
    let declared = cited.iter().any(|(t, own)| *own && supports(t));
    let supported = in_name || cited.iter().any(|(t, _)| supports(t));
    if !supported {
        verdict.confianza = "baja".into();
    } else if !declared && verdict.confianza == "alta" {
        verdict.confianza = "media".into();
    }
    verdict
}

async fn decide_species(
    client: &OllamaClient,
    speaker: &Speaker,
    evidence: &Evidence,
    items: &[Item<'_>],
    lines: &[usize],
    numbered: &str,
    notes: &str,
) -> anyhow::Result<Verdict> {
    let name_hints: Vec<&str> = speaker
        .aliases
        .iter()
        .flat_map(|a| species_in_name(a))
        .collect();
    let ranking: Vec<String> = evidence
        .ranking
        .iter()
        .map(|(species, s)| {
            format!(
                "{}: {} dias en que PERSONA lo declara, {} dias suyos, {} personas",
                full_species(species),
                s.declarations.len(),
                s.own_days.len(),
                s.other_authors.len()
            )
        })
        .collect();
    let user = format!(
        "Nombres de PERSONA: {}\nEmojis o palabras de especie en su nombre: {}\n{notes}\
         Conteo en todo el historial:\n{}\n\
         Lineas:\n{numbered}",
        speaker.aliases.join(", "),
        name_hints.join(", "),
        ranking.join("\n"),
    );
    let raw = client
        .chat_json(
            SPECIES_PROMPT,
            &user,
            &verdict_schema(),
            0.1,
            FINAL_OUTPUT_TOKENS,
        )
        .await?;
    let verdict: Verdict =
        serde_json::from_str(&raw).context("el modelo no devolvió un JSON válido")?;
    let cited: Vec<(&str, bool)> = verdict
        .evidencia
        .iter()
        .filter_map(|&n| lines.get(n))
        .map(|&i| {
            let item = &items[i];
            let declared = item.relation == Relation::Own && is_self_declaration(&item.msg.text);
            (item.msg.text.as_str(), declared)
        })
        .collect();
    let mut verdict = calibrate(verdict, &cited, &name_hints);
    let species = normalize(&verdict.especie);
    verdict.rasgos.retain(|r| {
        !species.contains(normalize(r).as_str())
            && !is_sensitive(r)
            && !is_human_talk(r)
            && is_backed(r, numbered)
    });
    Ok(verdict)
}

const PROFILE_PROMPT: &str = "\
Escribes la ficha de una persona de un grupo de amigos furros, a partir de observaciones ya \
sacadas de su chat. Nunca la trates como humano ni digas que es un personaje humano o humanoide. \
No digas que es furro, miembro del grupo ni de Medellin: se da por hecho. Espanol, tercera \
persona, frases concretas. Usa SOLO las observaciones: no inventes ni rellenes. Las que aparecen \
en mas tramos y las que muestra la persona pesan mas. No repitas frases entre campos ni digas la \
especie. Nunca incluyas sexo, suicidio, depresion, telefonos ni direcciones. Si un campo no tiene \
datos, dejalo vacio.
- personalidad: como se comporta con los demas miembros, maximo 35 palabras.
- gustos: lo que la persona opina que le gusta (juegos, objetos, comidas, colores), maximo 35 \
palabras. No pongas salud, orientacion, drogas, dinero ni delitos.
- chistes: con que la molestan y otros detalles de esas burlas, sacado unicamente de las \
observaciones [chiste_interno] y [apodo], conservando las palabras entre comillas; maximo 50 \
palabras.";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Sheet {
    #[serde(default)]
    personalidad: String,
    #[serde(default)]
    gustos: String,
    #[serde(default)]
    chistes: String,
}

fn sheet_schema() -> Value {
    let text = json!({ "type": "string" });
    json!({
        "type": "object",
        "required": ["personalidad", "gustos", "chistes"],
        "properties": { "personalidad": text, "gustos": text, "chistes": text }
    })
}

const NICKNAME_PROMPT: &str = "\
Un grupo de amigos se molesta muchisimo. Abajo hay palabras que se usan con PERSONA mucho mas que \
con los demas, cada una con un ejemplo. Elige SOLO las que sean un apodo de PERSONA o algo con lo \
que la molestan. Descarta nombres de otras personas, palabras comunes, nombres de juegos y verbos. \
Devuelve las elegidas tal cual aparecen.";

/// Parte mínima de los usos de la palabra en todo el grupo que deben ser sobre la persona.
const NICKNAME_SHARE: f64 = 0.03;
const NICKNAME_CANDIDATES: usize = 60;
const MAX_NICKNAMES: usize = 10;

struct Candidate {
    word: String,
    uses: usize,
    example: String,
}

/// Palabras que otros usan con la persona de forma desproporcionada. Lo cuenta el código: el
/// modelo no ve el grupo completo y no puede saber qué es propio de cada quien.
fn nickname_candidates(
    items: &[Item],
    messages: &[ChatMessage],
    speakers: &[Speaker],
    keys: &[String],
) -> Vec<Candidate> {
    let members: HashSet<String> = speakers
        .iter()
        .flat_map(|s| &s.aliases)
        .flat_map(|a| {
            normalize(a)
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    // Los @usuarios son menciones, no apodos.
    let handles: HashSet<String> = messages
        .iter()
        .flat_map(|m| m.text.split_whitespace())
        .filter_map(|w| w.strip_prefix('@'))
        .flat_map(|w| {
            normalize(w)
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    // Usos, autores distintos y un ejemplo, contando cada palabra una vez por mensaje.
    let mut about: HashMap<String, (usize, HashSet<usize>, &str)> = HashMap::new();
    for item in items.iter().filter(|i| i.relation != Relation::Own) {
        let n = normalize(&item.msg.text);
        for word in n.split_whitespace().collect::<HashSet<_>>() {
            let entry =
                about
                    .entry(word.to_string())
                    .or_insert((0, HashSet::new(), &item.msg.text));
            entry.0 += 1;
            entry.1.insert(item.msg.speaker);
        }
    }
    about.retain(|w, (uses, authors, _)| {
        *uses >= 3
            && authors.len() >= 2
            && w.chars().count() >= 4
            && !w.chars().all(|c| c.is_ascii_digit())
            && !members.contains(w)
            && !handles.contains(w)
            && !keys.iter().any(|k| k.trim() == w)
            && !is_off_limits_joke(w)
    });
    let mut total: HashMap<&str, usize> = about.keys().map(|w| (w.as_str(), 0)).collect();
    for m in messages {
        for word in normalize(&m.text)
            .split_whitespace()
            .collect::<HashSet<_>>()
        {
            if let Some(count) = total.get_mut(word) {
                *count += 1;
            }
        }
    }
    let mut ranked: Vec<(f64, Candidate)> = about
        .iter()
        .filter_map(|(word, (uses, _, example))| {
            let share = *uses as f64 / total[word.as_str()].max(1) as f64;
            (share >= NICKNAME_SHARE).then(|| {
                let candidate = Candidate {
                    word: word.clone(),
                    uses: *uses,
                    example: short(example, 120),
                };
                (*uses as f64 * share, candidate)
            })
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.word.cmp(&b.1.word)));
    ranked
        .into_iter()
        .take(NICKNAME_CANDIDATES)
        .map(|(_, c)| c)
        .collect()
}

/// Saludos, muletillas y relleno que se cuelan como si fueran apodos.
const NOT_NICKNAMES: &str = "hola holi holis jaja jeje jiji usted pues eres estas esta dice dime \
    mano viste entiendo parce sisas hagale charla quiere epoca elite ultimas oaaa jsjs \
    enlace correo copia sarcasmo";

/// Un nombre alargado ("rinnnn") y el normal ("Rin") son la misma palabra.
fn squash(text: &str) -> String {
    let mut out: Vec<char> = normalize(text).trim().chars().collect();
    out.dedup();
    out.into_iter().collect()
}

/// Quita muletillas, risas, trozos de nombres (propios o ajenos) y las repeticiones de un mismo
/// apodo.
pub(super) fn clean_nicknames(
    words: Vec<String>,
    names: &[String],
    others: &[String],
) -> Vec<String> {
    let stop: HashSet<String> = NOT_NICKNAMES.split_whitespace().map(squash).collect();
    let names: Vec<String> = names.iter().map(|n| squash(n)).collect();
    let others: Vec<String> = others.iter().map(|n| squash(n)).collect();
    let mut seen = HashSet::new();
    words
        .into_iter()
        .filter(|w| {
            let key = squash(w);
            let laugh = key.chars().all(|c| "jaeis ".contains(c)) && key.contains('j');
            // Un trozo del propio nombre o del usuario de otro miembro no es un apodo.
            let own = names
                .iter()
                .any(|n| *n == key || (key.len() >= 4 && n.starts_with(&key)));
            let someone = key.len() >= 4 && others.iter().any(|n| n.contains(&key));
            let single = key.strip_suffix('s').unwrap_or(&key).to_string();
            !key.is_empty()
                && !laugh
                && !stop.contains(&key)
                && !own
                && !someone
                && seen.insert(single)
        })
        .collect()
}

/// El modelo solo elige entre las candidatas; lo que no esté en la lista se descarta.
async fn pick_nicknames(client: &OllamaClient, candidates: &[Candidate]) -> Vec<String> {
    let schema = json!({
        "type": "object", "required": ["palabras"],
        "properties": { "palabras": {
            "type": "array", "maxItems": MAX_NICKNAMES, "items": { "type": "string" }
        }}
    });
    #[derive(Deserialize)]
    struct Out {
        palabras: Vec<String>,
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let list: String = candidates
        .iter()
        .map(|c| format!("- {} ({} veces). Ej: {}\n", c.word, c.uses, c.example))
        .collect();
    let chosen = client
        .chat_json(NICKNAME_PROMPT, &list, &schema, 0.1, 600)
        .await
        .and_then(|raw| Ok(serde_json::from_str::<Out>(&raw)?))
        .map(|o| o.palabras)
        .unwrap_or_else(|_| {
            println!("  no se pudieron elegir apodos");
            Vec::new()
        });
    let chosen: HashSet<String> = chosen.iter().map(|w| normalize(w)).collect();
    candidates
        .iter()
        .filter(|c| chosen.contains(&normalize(&c.word)))
        .map(|c| c.word.clone())
        .collect()
}

const PERSONALITY_PROMPT: &str = "\
Lees respuestas que PERSONA le escribio a otros miembros de un grupo de amigos furros. Describe \
como se comporta PERSONA con los demas: su tono, como molesta y como reacciona cuando la molestan, \
si apoya, organiza, propone o discute. Dos o tres frases concretas, maximo 40 palabras, en tercera \
persona y sin nombres propios. No la llames humano. No menciones sexo, salud, dinero ni depresion.";

async fn personality(client: &OllamaClient, items: &[Item<'_>]) -> anyhow::Result<String> {
    let replies: Vec<&Item> = items
        .iter()
        .filter(|i| {
            i.relation == Relation::Own
                && i.parent.is_some()
                && i.msg.text.split_whitespace().count() >= 4
        })
        .collect();
    let lines: String = spread(&replies, 90)
        .iter()
        .filter_map(|i| {
            let parent = i.parent?;
            Some(format!(
                "Le dicen: «{}» / PERSONA: {}\n",
                short(&parent.text, 100),
                short(&i.msg.text, 220)
            ))
        })
        .collect();
    if lines.is_empty() {
        return Ok(String::new());
    }
    let schema = json!({
        "type": "object", "required": ["personalidad"],
        "properties": { "personalidad": { "type": "string" } }
    });
    #[derive(Deserialize)]
    struct Out {
        personalidad: String,
    }
    let raw = client
        .chat_json(PERSONALITY_PROMPT, &lines, &schema, 0.2, 400)
        .await?;
    Ok(serde_json::from_str::<Out>(&raw)?.personalidad)
}

/// Todo lo que se sabe de la persona, por dimensiones.
#[derive(Debug, Clone, Default, Serialize)]
struct Dimensions {
    especie: String,
    confianza: String,
    nombre_fursona: String,
    rasgos: Vec<String>,
    personalidad: String,
    relaciones: Vec<Relationship>,
    chistes: String,
    apodos: Vec<String>,
    meets: Vec<Participation>,
    actividades: Vec<Participation>,
    actividades_improvisadas: Vec<(String, String)>,
    gustos: String,
    contradicciones: Vec<Contradiction>,
}

/// Los más recientes en los que de verdad estuvo.
fn attended(list: &[Participation], max: usize) -> String {
    let mut present: Vec<&Participation> = list.iter().filter(|p| p.status.present()).collect();
    present.sort_by_key(|p| std::cmp::Reverse(p.event.date));
    present
        .iter()
        .take(max)
        .map(|p| match p.event.date {
            Some(d) => format!("{} ({d})", p.event.title),
            None => p.event.title.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn sentence(text: &str, max_words: usize) -> String {
    let mut clean = trim_words(&unique_sentences(text), max_words);
    if !clean.is_empty() && !clean.ends_with(['.', '!', '?']) {
        clean.push('.');
    }
    clean
}

/// El texto que usa el bot. Va en orden de importancia porque el bot lo recorta.
fn compact_profile(d: &Dimensions) -> String {
    let mut parts = Vec::new();
    if d.especie != "desconocida" && !d.especie.is_empty() {
        let doubt = if d.confianza == "alta" || d.confianza == "confirmada" {
            ""
        } else {
            " (no es seguro)"
        };
        let mut fursona = format!("Fursona: {}{doubt}", full_species(&d.especie));
        if !d.nombre_fursona.trim().is_empty() {
            fursona.push_str(&format!(", llamada {}", d.nombre_fursona.trim()));
        }
        if !d.rasgos.is_empty() {
            fursona.push_str(&format!("; {}", d.rasgos.join(", ")));
        }
        parts.push(format!("{fursona}."));
    }
    parts.push(sentence(&strip_sensitive_sentences(&d.personalidad), 30));
    let jokes = sentence(&safe_jokes(&d.chistes), 40);
    if !jokes.is_empty() {
        parts.push(format!(
            "Chistes del grupo sobre esta persona (no son hechos): {jokes}"
        ));
    }
    let labelled = |label: &str, text: String| {
        if text.is_empty() {
            String::new()
        } else {
            format!("{label}: {text}.")
        }
    };
    // Solo los que los chistes no nombran ya: el bot recorta el texto.
    let told = normalize(&jokes);
    let missing: Vec<&str> = d
        .apodos
        .iter()
        .filter(|a| !told.contains(&normalize(a)))
        .map(String::as_str)
        .collect();
    parts.push(labelled("Le dicen", missing.join(", ")));
    let tastes = sentence(&strip_sensitive_sentences(&d.gustos), 30);
    parts.push(tastes);
    let close: Vec<&str> = d
        .relaciones
        .iter()
        .take(3)
        .map(|r| r.with.as_str())
        .collect();
    parts.push(labelled("Anda sobre todo con", close.join(", ")));
    parts.push(labelled("Meets", attended(&d.meets, 3)));
    parts.push(labelled("Actividades", attended(&d.actividades, 3)));
    if let Some(c) = d.contradicciones.first() {
        parts.push(format!("Por aclarar: {}", c.question));
    }
    parts.retain(|p| !p.is_empty());
    trim_words(&parts.join(" "), PROFILE_MAX_WORDS)
}

fn bullets<I: IntoIterator<Item = String>>(list: I) -> String {
    let out: String = list.into_iter().map(|l| format!("- {l}\n")).collect();
    if out.is_empty() {
        "Sin datos.\n".into()
    } else {
        out
    }
}

fn event_lines(list: &[Participation]) -> String {
    bullets(list.iter().map(|p| {
        let e = &p.event;
        let when = e.date.map_or("sin fecha".to_string(), |d| d.to_string());
        let detail: Vec<&str> = [e.time.as_str(), e.place.as_str()]
            .into_iter()
            .filter(|x| !x.is_empty())
            .collect();
        let proof = p
            .proof
            .first()
            .map(|x| format!(" · prueba: {}", short(x, 200)))
            .unwrap_or_default();
        format!(
            "{when} {} {} → **{}**{}{proof}",
            e.title,
            detail.join(", "),
            p.status.label(),
            if p.reacted { " (reaccionó)" } else { "" }
        )
    }))
}

/// Encuestas fijadas en las que la persona respondió o reaccionó.
fn poll_lines(pins: &[Pinned], items: &[Item], person: i64) -> String {
    bullets(pins.iter().filter_map(|p| {
        let poll = p.poll.as_deref()?;
        let said: Vec<&str> = items
            .iter()
            .filter(|i| i.relation == Relation::Own && i.msg.reply_to == Some(p.id))
            .map(|i| i.msg.text.as_str())
            .take(3)
            .collect();
        let reacted = p.reactors.contains(&person);
        let created = p.author == Some(person);
        if said.is_empty() && !reacted && !created {
            return None;
        }
        let mut what = Vec::new();
        if created {
            what.push("la creó".to_string());
        }
        if reacted {
            what.push("reaccionó".to_string());
        }
        if !said.is_empty() {
            what.push(format!("dijo «{}»", said.join("» «")));
        }
        Some(format!("{} {poll} → {}", day_of(p.ts), what.join(", ")))
    }))
}

fn render_report(
    name: &str,
    profile: &str,
    d: &Dimensions,
    explanation: &str,
    polls: &str,
    observations: &[String],
) -> String {
    let relations = bullets(d.relaciones.iter().map(|r| {
        format!(
            "**{}**: {} (le respondió {}, le respondieron {}, reacciones {})",
            r.with, r.how, r.sent, r.received, r.reactions
        )
    }));
    let improvised = bullets(
        d.actividades_improvisadas
            .iter()
            .map(|(when, what)| format!("{when} {what}")),
    );
    let contradictions = bullets(
        d.contradicciones
            .iter()
            .map(|c| format!("«{}» vs «{}» → {}", c.first, c.second, c.question)),
    );
    format!(
        "# {name}\n\n## Perfil para el bot\n\n{profile}\n\n\
         ## Especie\n\n{} (confianza {}). {}\nRasgos: {}\n{explanation}\n\n\
         ## Personalidad\n\n{}\n\n## Relaciones\n\n{relations}\n\
         ## Chistes\n\n{}\n\nLe dicen: {}\n\n\
         ## Meets\n\n{}\n## Actividades\n\n{}\nImprovisadas (del chat):\n\n{improvised}\n\
         ### Encuestas fijadas\n\n{polls}\n## Gustos\n\n{}\n\n\
         ## Contradicciones\n\n{contradictions}\n## Observaciones\n\n{}\n",
        full_species(&d.especie),
        d.confianza,
        "",
        d.rasgos.join(", "),
        d.personalidad,
        safe_jokes(&d.chistes),
        d.apodos.join(", "),
        event_lines(&d.meets),
        event_lines(&d.actividades),
        d.gustos,
        observations.join("\n"),
    )
}

/// "cuervo" se escribe como "ave (cuervo)": la especie general y la específica.
fn full_species(species: &str) -> String {
    match species_in(species).as_slice() {
        [one] => match parent(one) {
            Some(general) => format!("{general} ({one})"),
            None => species.to_string(),
        },
        _ => species.to_string(),
    }
}

/// Un rasgo solo vale si sus palabras aparecen en algún mensaje de las pruebas.
fn is_backed(trait_text: &str, evidence: &str) -> bool {
    let evidence = normalize(evidence);
    let wanted = words(trait_text);
    !wanted.is_empty() && wanted.iter().all(|w| evidence.contains(w.as_str()))
}

fn sentences(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive(['.', '!', '?'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// El modelo a veces repite la misma frase en dos campos.
fn unique_sentences(text: &str) -> String {
    let mut seen = HashSet::new();
    sentences(text)
        .filter(|s| !is_human_talk(s) && seen.insert(normalize(s)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn safe_jokes(text: &str) -> String {
    sentences(text)
        .filter(|s| !is_off_limits_joke(s))
        .collect::<Vec<_>>()
        .join(" ")
}

fn save_to_memory(path: &Path, speaker: &Speaker, profile: &str) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("no se pudo leer {}", path.display()))?;
    let Ok(mut memory) = serde_json::from_str::<MemoryFile>(&raw) else {
        bail!("{} no tiene el formato de memory.json", path.display());
    };
    let member = memory
        .members
        .iter_mut()
        .find(|m| m.telegram_id == speaker.telegram_id)
        .context("esa persona no está en memory.json")?;
    member.profile = Some(profile.to_string());
    member.name = speaker.name.clone();
    member.aliases = speaker.aliases.clone();
    // La copia se hace una sola vez, para conservar el original aunque se perfilen varias personas.
    let backup = path.with_extension("json.bak");
    if !backup.exists() {
        std::fs::write(backup, &raw)?;
    }
    write_atomic(path, &serde_json::to_string_pretty(&memory)?)
}

pub async fn run_profile(raw_args: &[String]) -> anyhow::Result<()> {
    let Some(args) = parse_args(raw_args)? else {
        print!("{HELP}");
        return Ok(());
    };

    println!("Leyendo {} ...", args.input.display());
    let Corpus {
        messages,
        mut speakers,
        ..
    } = load_corpus(
        &args.input,
        &LoadOptions {
            months: args.months,
            exclude_names: Vec::new(),
            exclude_ids: args.exclude_ids.clone(),
            max_message_chars: MESSAGE_CHARS,
        },
    )?;

    let people = load_people(args.people.as_deref())?;
    apply_people(&mut speakers, &people);

    if args.list {
        let mut order: Vec<&Speaker> = speakers.iter().collect();
        order.sort_by_key(|s| std::cmp::Reverse(s.message_count));
        for s in order {
            println!("{:>12}  {:>7}  {}", s.telegram_id, s.message_count, s.name);
        }
        return Ok(());
    }

    let target = find_person(&speakers, args.person.as_deref().unwrap_or_default())?;
    let speaker = &speakers[target];
    let keys = person_keys(&speakers, target, &args.aliases);
    let items = relevant_items(&messages, &speakers, target, &keys);
    let count = |r: Relation| items.iter().filter(|i| i.relation == r).count();
    println!(
        "{} ({}): {} mensajes propios, {} respuestas recibidas, {} menciones",
        speaker.name,
        speaker.telegram_id,
        count(Relation::Own),
        count(Relation::ReplyToThem),
        count(Relation::AboutThem)
    );

    let evidence = species_evidence(&items, speaker);
    println!("Especies encontradas (antes de que decida el modelo):");
    for (species, s) in &evidence.ranking {
        println!(
            "  {species}: {} días en que lo declara, {} días suyos, {} personas se lo asocian{}",
            s.declarations.len(),
            s.own_days.len(),
            s.other_authors.len(),
            if s.in_name {
                ", está en su nombre"
            } else {
                ""
            }
        );
    }

    let all_blocks = build_blocks(&items, &speakers, target);
    let total = all_blocks.len();
    let indexes = spread(&(0..total).collect::<Vec<_>>(), args.max_chunks);
    let mut all_blocks: Vec<Option<Block>> = all_blocks.into_iter().map(Some).collect();
    let blocks: Vec<Block> = indexes
        .iter()
        .filter_map(|&i| all_blocks[i].take())
        .collect();
    println!("Tramos: {} de {total}", blocks.len());
    if args.dry_run {
        println!("--dry-run: no se llamó a Ollama.");
        return Ok(());
    }

    let known = people.get(&speaker.telegram_id);
    let known_species = args
        .species
        .clone()
        .or_else(|| known.and_then(|p| p.especie.clone()));
    let header = format!("PERSONA se llama: {}\n\n", speaker.aliases.join(", "));

    let client = OllamaClient::new(&args.ollama_url, &args.model, 8192, false)?;
    client.check().await?;
    std::fs::create_dir_all(&args.out)?;
    let id = speaker.telegram_id;
    let observations = observe(
        &client,
        &header,
        &blocks,
        &args.out.join(format!("{id}.cache.jsonl")),
    )
    .await?;
    println!("Agrupando observaciones ...");
    let merged = merge(observations);
    // Antes de agrupar y filtrar: aquí todavía están los datos que se contradicen.
    let raw_facts: Vec<String> = merged
        .iter()
        .filter(|m| matches!(m.obs.category.as_str(), "vida" | "gustos" | "personalidad"))
        .take(CONTRADICTION_FACTS)
        .map(|m| m.obs.text.clone())
        .collect();
    let mut improvised: Vec<(String, String)> = merged
        .iter()
        .filter(|m| m.obs.category == "actividad" && m.obs.own)
        .map(|m| (m.obs.date.clone(), m.obs.text.clone()))
        .collect();
    improvised.sort_by(|a, b| b.0.cmp(&a.0));
    improvised.truncate(12);
    let merged = select(group(&client, merged).await, blocks.len());
    let notes: String = args
        .notes
        .iter()
        .map(|n| format!("- (dato confirmado) {n}\n"))
        .collect();

    // Pruebas numeradas, hasta llenar el contexto.
    let mut numbered = String::new();
    let mut lines: Vec<usize> = Vec::new();
    for &i in &evidence.lines {
        let line = format!(
            "[{}] {}\n",
            lines.len(),
            render(&items[i], &speakers, target)
        );
        if numbered.chars().count() + line.chars().count() > EVIDENCE_CHARS {
            break;
        }
        numbered.push_str(&line);
        lines.push(i);
    }

    println!("Decidiendo la especie ...");
    let verdict = match &known_species {
        Some(known) => Verdict {
            especie: known.clone(),
            confianza: "confirmada".into(),
            explicacion: "Dada a mano.".into(),
            ..Verdict::default()
        },
        None => {
            decide_species(
                &client, speaker, &evidence, &items, &lines, &numbered, &notes,
            )
            .await?
        }
    };

    println!("Buscando apodos ...");
    let candidates = nickname_candidates(&items, &messages, &speakers, &keys);
    // Los confirmados a mano van primero y no se filtran.
    let mut nicknames = known.map(|p| p.apodos.clone()).unwrap_or_default();
    let own_names: Vec<String> = speaker
        .aliases
        .iter()
        .flat_map(|a| std::iter::once(a.as_str()).chain(a.split_whitespace()))
        .map(str::to_string)
        .collect();
    // Nombres y @usuarios de los demás.
    let other_names: Vec<String> = speakers
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != target)
        .flat_map(|(_, s)| s.aliases.iter())
        .flat_map(|a| a.split_whitespace())
        .map(str::to_string)
        .chain(
            messages
                .iter()
                .flat_map(|m| m.text.split_whitespace())
                .filter_map(|w| w.strip_prefix('@'))
                .map(str::to_string),
        )
        .filter(|n| !keys.iter().any(|k| normalize(n).contains(k.trim())))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let chosen = pick_nicknames(&client, &candidates).await;
    for word in clean_nicknames(chosen, &own_names, &other_names) {
        if !nicknames.iter().any(|n| squash(n) == squash(&word)) {
            nicknames.push(word);
        }
    }

    println!("Redactando personalidad, gustos y chistes ...");
    let observation_list: Vec<String> = merged.iter().map(observation_line).collect();
    let user = format!(
        "Persona: {}\n{notes}Observaciones:\n{}\n- [apodo] Otros le dicen: '{}'",
        prompt_name(&speaker.name),
        observation_list.join("\n"),
        nicknames.join("', '")
    );
    let raw = client
        .chat_json(
            PROFILE_PROMPT,
            &user,
            &sheet_schema(),
            0.2,
            FINAL_OUTPUT_TOKENS,
        )
        .await?;
    let mut sheet: Sheet =
        serde_json::from_str(&raw).context("el modelo no devolvió un JSON válido")?;
    // Sin observaciones que lo respalden, lo que escriba el modelo es inventado.
    if !merged.iter().any(|m| is_joke(&m.obs.category)) && nicknames.is_empty() {
        sheet.chistes.clear();
    }

    println!("Analizando relaciones ...");
    let relations = social::relationships(&client, &messages, &speakers, target).await;

    println!("Leyendo mensajes fijados ...");
    let pins = load_pins(&args.input, args.months, MESSAGE_CHARS)?;
    println!("Fijados: {}", pins.len());
    let catalog = events::catalog(&client, &pins, &args.out.join("eventos.cache.jsonl")).await?;
    let count_kind = |k: Kind| catalog.iter().filter(|e| e.kind == k).count();
    println!(
        "Eventos del grupo: {} meets, {} actividades. Revisando participación ...",
        count_kind(Kind::Meet),
        count_kind(Kind::Actividad)
    );
    let event_input: Vec<events::Line> = items
        .iter()
        .map(|i| events::Line {
            ts: i.msg.ts,
            reply_to: i.msg.reply_to,
            own: i.relation == Relation::Own,
            rendered: render(i, &speakers, target),
            text: i.msg.text.clone(),
        })
        .collect();
    let (meets, activities): (Vec<Participation>, Vec<Participation>) =
        events::participation(&client, &catalog, &pins, &event_input, id)
            .await
            .into_iter()
            .partition(|p| p.event.kind == Kind::Meet);

    println!("Buscando contradicciones ...");
    let mut facts = raw_facts;
    facts.extend(
        relations
            .iter()
            .filter(|r| !r.how.is_empty())
            .map(|r| format!("con {}: {}", r.with, r.how)),
    );

    let dimensions = Dimensions {
        especie: verdict.especie.clone(),
        confianza: verdict.confianza.clone(),
        nombre_fursona: verdict.nombre_fursona.clone(),
        rasgos: verdict.rasgos.clone(),
        personalidad: match personality(&client, &items).await {
            Ok(text) if !text.trim().is_empty() => {
                let name = prompt_name(&speaker.name);
                strip_sensitive_sentences(
                    &text
                        .replace("PERSONA", &name)
                        .replace("Persona ", &format!("{name} ")),
                )
            }
            _ => sheet.personalidad,
        },
        relaciones: relations,
        chistes: safe_jokes(&sheet.chistes),
        apodos: nicknames,
        meets,
        actividades: activities,
        actividades_improvisadas: improvised,
        gustos: strip_sensitive_sentences(&sheet.gustos),
        contradicciones: social::contradictions(&client, &facts).await,
    };
    let profile = compact_profile(&dimensions);

    let report = render_report(
        &speaker.name,
        &profile,
        &dimensions,
        &verdict.explicacion,
        &poll_lines(&pins, &items, id),
        &observation_list,
    );
    let report_path = args.out.join(format!("{id}.md"));
    write_atomic(&report_path, &report)?;
    // Las dimensiones por separado, para que la memoria se pueda ir actualizando.
    write_atomic(
        &args.out.join(format!("{id}.json")),
        &serde_json::to_string_pretty(&dimensions)?,
    )?;
    println!(
        "Especie: {} (confianza {})\nRevisa: {}",
        full_species(&verdict.especie),
        verdict.confianza,
        report_path.display()
    );
    if let Some(memory) = &args.memory {
        save_to_memory(memory, speaker, &profile)?;
        println!("Perfil guardado en {}", memory.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speaker(id: i64, name: &str) -> Speaker {
        Speaker {
            telegram_id: id,
            name: name.into(),
            aliases: vec![name.into()],
            message_count: 1,
        }
    }

    fn msg(id: i64, speaker: usize, text: &str, reply_to: Option<i64>) -> ChatMessage {
        ChatMessage {
            id,
            speaker,
            text: text.into(),
            reply_to,
            ts: id,
            ..Default::default()
        }
    }

    #[test]
    fn toma_lo_propio_las_respuestas_y_las_menciones() {
        let speakers = vec![speaker(1, "Kiro"), speaker(2, "Beto"), speaker(3, "Caro")];
        let messages = vec![
            msg(1, 0, "soy un zorro artico", None),
            msg(2, 1, "claro que si", Some(1)),
            msg(3, 2, "donde esta kiro hoy", None),
            msg(4, 2, "nada que ver", None),
        ];
        let keys = person_keys(&speakers, 0, &[]);
        let items = relevant_items(&messages, &speakers, 0, &keys);
        let relations: Vec<Relation> = items.iter().map(|i| i.relation).collect();
        assert_eq!(
            relations,
            [Relation::Own, Relation::ReplyToThem, Relation::AboutThem]
        );
        assert!(render(&items[1], &speakers, 0).contains("responde a PERSONA"));
        let evidence = species_evidence(&items, &speakers[0]);
        assert_eq!(evidence.ranking[0].0, "zorro");
        assert_eq!(evidence.ranking[0].1.declarations.len(), 1);
    }

    #[test]
    fn la_confianza_depende_de_las_pruebas() {
        let verdict = |especie: &str| Verdict {
            especie: especie.into(),
            confianza: "alta".into(),
            ..Verdict::default()
        };
        let own = calibrate(verdict("zorro"), &[("soy un zorro", true)], &[]);
        assert_eq!(own.confianza, "alta");
        let others = calibrate(verdict("zorro"), &[("ese zorrito", false)], &[]);
        assert_eq!(others.confianza, "media");
        let unrelated = calibrate(verdict("zorro"), &[("ese lobo", false)], &[]);
        assert_eq!(unrelated.confianza, "baja");
        assert_eq!(calibrate(verdict("zorro"), &[], &[]).especie, "desconocida");
    }

    #[test]
    fn con_poco_historial_basta_con_que_lo_muestre_la_persona() {
        let obs = |category: &str, text: &str, own: bool| Observation {
            category: category.into(),
            text: text.into(),
            own,
            lines: 1,
            date: String::new(),
        };
        let merged = merge(vec![
            vec![
                obs("gustos", "le gusta el cafe", true),
                obs("vida", "es astronauta", false),
                obs("chiste_interno", "le dicen panadero", false),
            ],
            vec![obs("chiste_interno", "le dicen panadero", false)],
        ]);
        let kept = select(merged, 2);
        let texts: Vec<&str> = kept.iter().map(|m| m.obs.text.as_str()).collect();
        assert_eq!(texts, ["le dicen panadero", "le gusta el cafe"]);
    }

    #[test]
    fn los_chistes_pasan_marcados_y_los_temas_vetados_no() {
        let dimensions = Dimensions {
            especie: "venado".into(),
            confianza: "confirmada".into(),
            personalidad: "Es amable. Es amable.".into(),
            chistes: "Le dicen 'twink'. Le hacen chistes de sexo.".into(),
            apodos: vec!["briefs".into()],
            ..Dimensions::default()
        };
        assert_eq!(
            compact_profile(&dimensions),
            "Fursona: venado. Es amable. Chistes del grupo sobre esta persona (no son hechos): \
             Le dicen 'twink'. Le dicen: briefs."
        );
    }

    #[test]
    fn un_apodo_debe_repetirse_y_ser_propio_de_la_persona() {
        let speakers = vec![speaker(1, "Kiro"), speaker(2, "Beto"), speaker(3, "Caro")];
        let mut messages = vec![
            msg(1, 0, "hola", None),
            msg(2, 1, "calcetines venga bueno", Some(1)),
            msg(3, 2, "ay calcetines bueno", Some(1)),
            msg(4, 1, "calcetines Kiro bueno", Some(1)),
        ];
        messages.extend((5..200).map(|i| msg(i, 1, "bueno", None)));
        let items = relevant_items(&messages, &speakers, 0, &[]);
        let found = nickname_candidates(&items, &messages, &speakers, &[normalize("Kiro")]);
        let words: Vec<&str> = found.iter().map(|c| c.word.as_str()).collect();
        assert_eq!(words, ["calcetines"]);
    }

    #[test]
    fn los_apodos_no_llevan_basura() {
        let words = [
            "hola", "jajaja", "rinnnnn", "Sapo", "sapooo", "sapos", "cortito", "zafi", "zafiro",
            "enlace",
        ]
        .map(String::from);
        let own = ["Rin".to_string()];
        let others = ["ElZafiroAzul".to_string()];
        assert_eq!(
            clean_nicknames(words.to_vec(), &own, &others),
            ["Sapo", "cortito"]
        );
    }

    #[test]
    fn agrupa_y_exige_repeticion_con_mucho_historial() {
        let item = |text: &str, block: usize| Merged {
            obs: Observation {
                category: "gustos".into(),
                text: text.into(),
                own: true,
                lines: 1,
                date: String::new(),
            },
            words: words(text),
            blocks: HashSet::from([block]),
        };
        let batch = [
            item("juega Factorio", 0),
            item("le gusta automatizar fabricas", 1),
            item("comio arepa", 2),
        ];
        let group = Group {
            dato: "Juega a automatizar fabricas".into(),
            ids: vec![0, 1, 9, 0],
        };
        let kept = select(apply_groups(&batch, vec![group]), 10);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].obs.text, "Juega a automatizar fabricas");
        assert_eq!(kept[0].blocks.len(), 2);
    }

    #[test]
    fn nadie_es_humano_y_los_rasgos_necesitan_prueba() {
        assert!(is_human_talk("tiene un fursona de tipo humanoide"));
        assert_eq!(full_species("cuervo"), "ave (cuervo)");
        assert!(is_backed("plumas negras", "mis plumas son negras"));
        assert!(!is_backed("plumas amarillas", "mis plumas son negras"));
    }

    #[test]
    fn un_chiste_debe_citar_una_palabra_del_chat() {
        let chat = "Beto: callate panadero";
        assert!(is_concrete("apodo", "le dicen 'panadero'", chat));
        assert!(!is_concrete("chiste_interno", "le hacen bromas", chat));
        assert!(!is_concrete(
            "chiste_interno",
            "le dicen 'astronauta'",
            chat
        ));
    }

    #[test]
    fn descarta_observaciones_sin_prueba() {
        let block = Block {
            text: String::new(),
            own: vec![false, true],
            dates: vec!["2026-01-01".into(), "2026-01-02".into()],
        };
        let raw = |ids: Vec<usize>| RawObservation {
            categoria: "gustos".into(),
            dato: "le gusta dibujar".into(),
            ids,
        };
        let out = validate(vec![raw(vec![1]), raw(vec![9]), raw(vec![])], &block);
        assert_eq!(out.len(), 1);
        assert!(out[0].own);
    }
}
