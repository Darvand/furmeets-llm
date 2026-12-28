//! Extracción de eventos y datos de miembros por tramo, con validación de lo que devuelve el LLM
//! y progreso reanudable en un `.jsonl` local.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::Path,
};

use super::{chunk::Chunk, ollama::OllamaClient};

pub const EVENT_KINDS: [&str; 5] = [
    "meet",
    "funa",
    "momento_importante",
    "actividad",
    "anecdota",
];

const MAX_TITLE_CHARS: usize = 120;
const MAX_DETAIL_CHARS: usize = 400;
const MAX_FACT_CHARS: usize = 200;
const MAX_NICKNAME_CHARS: usize = 40;
const MIN_DETAIL_CHARS: usize = 25;
/// Tope de tokens de salida por tramo (una respuesta normal usa ~800-1.100). Con ~3.600 de
/// entrada y ~600 del prompt, 3.072 de salida siguen cabiendo en un contexto de 8.192.
const MAX_OUTPUT_TOKENS: u32 = 3072;
/// Sube cuando cambian el prompt o el esquema: invalida el progreso guardado con la versión
/// anterior para no mezclar resultados de prompts distintos.
pub const EXTRACTION_VERSION: u32 = 4;

/// Temas que no se guardan como dato de una persona (ya sea por privacidad o porque en este
/// grupo casi siempre son bromas). Segunda capa por si el modelo ignora la instrucción del prompt.
const SENSITIVE_TERMS: [&str; 24] = [
    "orientacion",
    "sexual",
    "bisexual",
    "homosexual",
    "lesbiana",
    "pansexual",
    "depresion",
    "suicid",
    "ansiedad",
    "autolesion",
    "enfermedad",
    "diagnostic",
    "embarazo",
    "droga",
    "cocaina",
    "marihuana",
    "lavar plata",
    "lavar dinero",
    "evadir",
    "impuestos",
    "vih",
    "trastorno",
    "psiquiatr",
    "medicacion",
];

/// Frases de relleno que el modelo escribe cuando no tiene nada concreto que decir.
const FILLER_PHRASES: [&str; 10] = [
    "participa en conversacion",
    "participa en discusion",
    "no se proporcion",
    "no se especific",
    "temas diversos",
    "temas cotidianos",
    "sin mas detalles",
    "no hay mas datos",
    "relacion con otros miembros",
    "miembro del grupo de la comunidad",
];

/// Minúsculas y sin tildes, para comparar.
fn fold(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' => 'a',
            'é' | 'è' | 'ë' => 'e',
            'í' | 'ì' | 'ï' => 'i',
            'ó' | 'ò' | 'ö' => 'o',
            'ú' | 'ù' | 'ü' => 'u',
            other => other,
        })
        .collect()
}

pub fn is_sensitive(text: &str) -> bool {
    let folded = fold(text);
    SENSITIVE_TERMS.iter().any(|t| {
        if *t == "vih" {
            // Palabra completa: "vih" aparece dentro de otras palabras.
            folded
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == "vih")
        } else {
            folded.contains(t)
        }
    })
}

pub fn is_filler(text: &str) -> bool {
    let folded = fold(text);
    FILLER_PHRASES.iter().any(|p| folded.contains(p))
}

/// Lo que no se guarda ni como chiste: el bot lo repetiría en el grupo.
pub fn is_off_limits_joke(text: &str) -> bool {
    let folded = fold(text);
    ["suicid", "autolesion", "depresion", "comio a ", "follar", "culear"]
        .iter()
        .any(|t| folded.contains(t))
        // Palabra completa: "bisexual" es un chiste de orientación, no sobre sexo.
        || folded
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| matches!(w, "sexo" | "sexual" | "sexuales"))
}

/// Quita de un texto (p. ej. un perfil generado) las oraciones sensibles o de puro relleno.
pub fn strip_sensitive_sentences(text: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    for sentence in text.split_inclusive(['.', '!', '?']) {
        if !is_sensitive(sentence) && !is_filler(sentence) {
            kept.push(sentence.trim().to_string());
        }
    }
    kept.join(" ").trim().to_string()
}

pub const SYSTEM_PROMPT: &str = "\
Analizas un fragmento de un chat de grupo de la comunidad furry de Medellin (espanol colombiano, \
con mucha jerga y bromas). Cada linea es `#id Nombre: texto`; varios mensajes seguidos de la misma \
persona van unidos por ` / `. Extrae SOLO lo que se dice en el fragmento:

1. `eventos`: cosas que pasaron o se organizaron. Tipos:
   - meet: una reunion presencial (cuando, donde, quienes van, planes).
   - funa: acusacion o reclamo publico contra un miembro por algo que hizo.
   - momento_importante: noticia o suceso que marca al grupo (una llegada, una despedida, un conflicto, un anuncio).
   - actividad: plan o juego del grupo (torneo, salida, intercambio, evento en linea).
   - anecdota: historia graciosa o memorable.
   `importancia` de 1 a 5: 5 = afecta a todo el grupo o es un evento grande confirmado; 4 = muy comentado \
o con fecha y lugar; 3 = relevante para varias personas; 2 = menor; 1 = trivial. \
Las bromas sueltas y las conversaciones casuales NO son eventos: devuelve una lista vacia si no hay nada.
2. `miembros`: datos duraderos de una persona (gustos, fursona o especie, profesion, edad, ciudad, \
rol en el grupo, relaciones). Cada hecho en tus propias palabras, corto y concreto; NUNCA copies \
mensajes literales. `apodos` solo si el texto muestra claramente que a esa persona la llaman asi; \
si no, lista vacia.

Reglas: no inventes nada que no este en el texto; no atribuyas a una persona lo que dijo otra; \
en `id` y `participantes` usa el numero que va despues de `#` (no nombres); escribe en espanol.

Las bromas, ironias, exageraciones y chistes recurrentes del grupo NO son hechos: ignora lo que \
suene a chiste y nunca los atribuyas a una persona. No registres orientacion ni actividad sexual, \
salud, problemas emocionales, dinero, delitos ni acusaciones sin confirmar sobre una persona. El \
tema de una conversacion entre varios NO es un dato personal de cada uno. `importancia`: casi todo \
lo que pasa es 1 o 2; usa 3 o mas solo para meets, funas reales, anuncios o sucesos que el grupo \
recordaria dentro de un mes.

Limites: maximo 6 eventos; en cada evento `participantes` solo quienes lo protagonizan (maximo 6, \
nunca todo el grupo); en `miembros` incluye solo a quien tenga datos concretos y duraderos \
(maximo 12 personas, maximo 3 hechos de menos de 20 palabras cada uno). No incluyas hechos vagos \
como 'participa en la conversacion'.";

// ---------------------------------------------------------------------------------------------
// Tipos
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawEvent {
    pub tipo: String,
    pub titulo: String,
    #[serde(default)]
    pub detalle: String,
    #[serde(default)]
    pub participantes: Vec<i64>,
    #[serde(default)]
    pub importancia: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawMember {
    pub id: i64,
    #[serde(default)]
    pub apodos: Vec<String>,
    #[serde(default)]
    pub hechos: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChunkResult {
    #[serde(default)]
    pub eventos: Vec<RawEvent>,
    #[serde(default)]
    pub miembros: Vec<RawMember>,
}

pub fn chunk_schema() -> Value {
    json!({
        "type": "object",
        "required": ["eventos", "miembros"],
        "properties": {
            "eventos": {
                "type": "array",
                "maxItems": 6,
                "items": {
                    "type": "object",
                    "required": ["tipo", "titulo", "detalle", "participantes", "importancia"],
                    "properties": {
                        "tipo": { "type": "string", "enum": EVENT_KINDS },
                        "titulo": { "type": "string" },
                        "detalle": { "type": "string" },
                        "participantes": { "type": "array", "maxItems": 6, "items": { "type": "integer" } },
                        "importancia": { "type": "integer", "minimum": 1, "maximum": 5 }
                    }
                }
            },
            "miembros": {
                "type": "array",
                "maxItems": 12,
                "items": {
                    "type": "object",
                    "required": ["id", "apodos", "hechos"],
                    "properties": {
                        "id": { "type": "integer" },
                        "apodos": { "type": "array", "maxItems": 2, "items": { "type": "string" } },
                        "hechos": { "type": "array", "maxItems": 3, "items": { "type": "string" } }
                    }
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Validación
// ---------------------------------------------------------------------------------------------

fn truncate_chars(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

fn is_kind_name(text: &str) -> bool {
    let folded = fold(text).replace([' ', '-'], "_");
    EVENT_KINDS.contains(&folded.trim())
}

/// Un hecho cuyo sujeto es otro miembro del tramo ("Bruno tiene 18 años" bajo el id de Carla)
/// es un cruce de atribución del modelo.
fn starts_with_other_member(fact: &str, id: i64, chunk: &Chunk) -> bool {
    let folded = fold(fact.trim());
    chunk
        .speakers
        .iter()
        .zip(&chunk.names)
        .filter(|(&s, name)| s as i64 != id && name.chars().count() >= 4 && *name != "miembro")
        .any(|(_, name)| folded.starts_with(&fold(name)))
}

/// Descarta o corrige lo que el modelo devuelve fuera de lo esperado:
/// ids que no hablan en el tramo, tipos desconocidos, textos vacíos o larguísimos y apodos que
/// no aparecen en el texto (el modelo tiende a inventarlos).
pub fn sanitize(result: ChunkResult, chunk: &Chunk) -> ChunkResult {
    let in_chunk: HashSet<i64> = chunk.speakers.iter().map(|&s| s as i64).collect();
    let chunk_lower = chunk.text.to_lowercase();

    let eventos = result
        .eventos
        .into_iter()
        .filter(|e| {
            EVENT_KINDS.contains(&e.tipo.as_str())
                && !e.titulo.trim().is_empty()
                // A veces el modelo vuelca el nombre del tipo en el título.
                && !is_kind_name(&e.titulo)
        })
        .map(|mut e| {
            e.titulo = truncate_chars(&e.titulo, MAX_TITLE_CHARS);
            e.detalle = truncate_chars(&e.detalle, MAX_DETAIL_CHARS);
            // Detalle inútil (vacío, muy corto o el nombre del tipo): se usa el título.
            if e.detalle.chars().count() < MIN_DETAIL_CHARS || is_kind_name(&e.detalle) {
                e.detalle = e.titulo.clone();
            }
            e.importancia = e.importancia.clamp(1, 5);
            e.participantes.retain(|p| in_chunk.contains(p));
            e.participantes.sort_unstable();
            e.participantes.dedup();
            e
        })
        .collect();

    let mut miembros: Vec<RawMember> = Vec::new();
    for m in result.miembros {
        if !in_chunk.contains(&m.id) {
            continue;
        }
        let apodos: Vec<String> = m
            .apodos
            .iter()
            .map(|a| truncate_chars(a, MAX_NICKNAME_CHARS))
            .filter(|a| a.chars().count() >= 2 && chunk_lower.contains(&a.to_lowercase()))
            .collect();
        let hechos: Vec<String> = m
            .hechos
            .iter()
            .map(|h| truncate_chars(h, MAX_FACT_CHARS))
            .filter(|h| {
                !h.is_empty()
                    && !is_sensitive(h)
                    && !is_filler(h)
                    && !starts_with_other_member(h, m.id, chunk)
            })
            .collect();
        if apodos.is_empty() && hechos.is_empty() {
            continue;
        }
        match miembros.iter_mut().find(|x| x.id == m.id) {
            Some(existing) => {
                existing.apodos.extend(apodos);
                existing.hechos.extend(hechos);
            }
            None => miembros.push(RawMember {
                id: m.id,
                apodos,
                hechos,
            }),
        }
    }

    ChunkResult { eventos, miembros }
}

/// Llama al modelo y, si la respuesta no sirve (JSON inválido o cortada por el tope de tokens),
/// reintenta una vez con otra temperatura.
pub async fn extract_chunk(client: &OllamaClient, chunk: &Chunk) -> anyhow::Result<ChunkResult> {
    let user = format!("Fragmento del chat:\n{}", chunk.text);
    let schema = chunk_schema();
    let mut last_err: Option<anyhow::Error> = None;
    for temperature in [0.2_f32, 0.5] {
        let attempt = client
            .chat_json(
                SYSTEM_PROMPT,
                &user,
                &schema,
                temperature,
                MAX_OUTPUT_TOKENS,
            )
            .await
            .and_then(|raw| {
                serde_json::from_str::<ChunkResult>(&raw)
                    .context("el modelo no devolvió un JSON válido")
            });
        match attempt {
            Ok(parsed) => return Ok(sanitize(parsed, chunk)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.expect("al menos un intento"))
}

// ---------------------------------------------------------------------------------------------
// Progreso reanudable
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct ProgressHeader {
    fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEntry {
    pub chunk: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub result: ChunkResult,
}

pub struct Progress {
    file: File,
    pub done: Vec<ProgressEntry>,
}

impl Progress {
    /// Abre (o crea) el archivo de progreso. Si ya existe con otra configuración, falla para no
    /// mezclar resultados de corridas distintas.
    pub fn open(path: &Path, fingerprint: &str, restart: bool) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        if restart && path.exists() {
            std::fs::remove_file(path)?;
        }

        let mut done = Vec::new();
        if path.exists() {
            let reader = BufReader::new(File::open(path)?);
            let mut lines = reader.lines();
            if let Some(first) = lines.next() {
                let header: ProgressHeader = serde_json::from_str(&first?)
                    .context("el archivo de progreso está dañado; bórralo o usa --restart")?;
                if header.fingerprint != fingerprint {
                    anyhow::bail!(
                        "el archivo de progreso es de una corrida con otra configuración. \
                         Usa --restart para empezar de cero o el mismo conjunto de opciones."
                    );
                }
            }
            for line in lines {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                // Una última línea cortada por una interrupción se ignora: ese tramo se repite.
                if let Ok(entry) = serde_json::from_str::<ProgressEntry>(&line) {
                    done.push(entry);
                }
            }
        }

        let new_file = !path.exists();
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        if new_file {
            writeln!(
                file,
                "{}",
                serde_json::to_string(&ProgressHeader {
                    fingerprint: fingerprint.to_string()
                })?
            )?;
            file.flush()?;
        }
        Ok(Self { file, done })
    }

    pub fn is_done(&self, chunk: &Chunk) -> bool {
        self.done
            .iter()
            .any(|e| e.chunk == chunk.index && e.start_ts == chunk.start_ts)
    }

    pub fn record(&mut self, entry: ProgressEntry) -> anyhow::Result<()> {
        writeln!(self.file, "{}", serde_json::to_string(&entry)?)?;
        self.file.flush()?;
        self.done.push(entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(text: &str, speakers: Vec<usize>) -> Chunk {
        Chunk {
            index: 0,
            start_ts: 100,
            end_ts: 200,
            text: text.to_string(),
            names: speakers.iter().map(|s| format!("n{s}")).collect(),
            speakers,
            message_count: 3,
        }
    }

    fn event(tipo: &str, titulo: &str, participantes: Vec<i64>, importancia: i64) -> RawEvent {
        RawEvent {
            tipo: tipo.to_string(),
            titulo: titulo.to_string(),
            detalle: "detalle".to_string(),
            participantes,
            importancia,
        }
    }

    #[test]
    fn el_esquema_exige_los_tipos_validos() {
        let schema = chunk_schema();
        let kinds = &schema["properties"]["eventos"]["items"]["properties"]["tipo"]["enum"];
        assert_eq!(kinds.as_array().unwrap().len(), EVENT_KINDS.len());
    }

    #[test]
    fn detecta_temas_sensibles_con_o_sin_tildes() {
        assert!(is_sensitive(
            "Es sexualmente abierto y menciona su orientación"
        ));
        assert!(is_sensitive("Se preocupa por su ANSIEDAD social"));
        assert!(is_sensitive("Ayuda a lavar plata con un negocio"));
        assert!(is_sensitive("Evade impuestos"));
        assert!(is_sensitive("Tiene VIH"));
        assert!(!is_sensitive("Le gusta el cafe y dibujar"));
        // "vih" solo cuenta como palabra completa.
        assert!(!is_sensitive("Archivihoso"));
    }

    #[test]
    fn quita_solo_las_oraciones_sensibles() {
        let t = "Es loboide y le gusta el queso. Sufre de ansiedad social. Trabaja como disenador.";
        assert_eq!(
            strip_sensitive_sentences(t),
            "Es loboide y le gusta el queso. Trabaja como disenador."
        );
        assert_eq!(strip_sensitive_sentences("Tiene depresion."), "");
    }

    #[test]
    fn sanitize_descarta_hechos_sensibles() {
        let c = chunk("#1 Ana: hola", vec![1]);
        let out = sanitize(
            ChunkResult {
                eventos: vec![],
                miembros: vec![RawMember {
                    id: 1,
                    apodos: vec![],
                    hechos: vec![
                        "Menciona su orientacion sexual".into(),
                        "Le gusta dibujar".into(),
                    ],
                }],
            },
            &c,
        );
        assert_eq!(out.miembros[0].hechos, vec!["Le gusta dibujar".to_string()]);
    }

    fn chunk_con_nombres(names: &[&str]) -> Chunk {
        Chunk {
            index: 0,
            start_ts: 100,
            end_ts: 200,
            text: "#0 x: hola".to_string(),
            speakers: (0..names.len()).collect(),
            names: names.iter().map(|n| n.to_string()).collect(),
            message_count: 1,
        }
    }

    #[test]
    fn sanitize_descarta_hechos_cuyo_sujeto_es_otro_miembro() {
        let c = chunk_con_nombres(&["Carla", "Bruno", "Ana"]);
        let out = sanitize(
            ChunkResult {
                eventos: vec![],
                miembros: vec![RawMember {
                    id: 0,
                    apodos: vec![],
                    hechos: vec![
                        "Bruno toca la guitarra y cocina".into(),
                        "Es amigo de Bruno y le gusta el queso".into(),
                        "Ana es su prima".into(),
                    ],
                }],
            },
            &c,
        );
        // "Bruno ..." es de otro; "Es amigo de Bruno" es de Carla; "Ana" es muy corto para decidir.
        assert_eq!(out.miembros[0].hechos.len(), 2);
        assert!(out.miembros[0]
            .hechos
            .iter()
            .all(|h| !h.starts_with("Bruno")));
    }

    #[test]
    fn sanitize_arregla_eventos_con_el_tipo_como_texto() {
        let c = chunk("#1 Ana: hola", vec![1]);
        let out = sanitize(
            ChunkResult {
                eventos: vec![
                    event("meet", "Momento_importante", vec![], 4),
                    event("meet", "Meet Halloween 2026", vec![], 4),
                ],
                miembros: vec![],
            },
            &c,
        );
        assert_eq!(out.eventos.len(), 1);
        // detalle "detalle" (7 caracteres) no sirve: se usa el título.
        assert_eq!(out.eventos[0].detalle, "Meet Halloween 2026");
    }

    #[test]
    fn detecta_relleno() {
        assert!(is_filler(
            "Participa en conversaciones sobre temas diversos."
        ));
        assert!(is_filler("No se proporcionaron otros detalles."));
        assert!(!is_filler("Dibuja pájaros y vende comisiones."));
        assert_eq!(
            strip_sensitive_sentences("Es un loboide. Participa en conversaciones. Dibuja mucho."),
            "Es un loboide. Dibuja mucho."
        );
    }

    #[test]
    fn el_esquema_acota_el_tamano_de_la_salida() {
        // Sin estas cotas, en tramos con mucha gente el modelo lista a todos los hablantes y
        // supera el tope de tokens (ocurrió en el primer piloto).
        let s = chunk_schema();
        let eventos = &s["properties"]["eventos"];
        let miembros = &s["properties"]["miembros"];
        assert_eq!(eventos["maxItems"], 6);
        assert_eq!(
            eventos["items"]["properties"]["participantes"]["maxItems"],
            6
        );
        assert_eq!(miembros["maxItems"], 12);
        assert_eq!(miembros["items"]["properties"]["hechos"]["maxItems"], 3);
        assert_eq!(miembros["items"]["properties"]["apodos"]["maxItems"], 2);
        assert!(SYSTEM_PROMPT.contains("maximo 6 eventos"));
    }

    #[test]
    fn sanitize_filtra_eventos_y_ajusta_importancia() {
        let c = chunk("#1 Ana: hola", vec![1, 2]);
        let result = ChunkResult {
            eventos: vec![
                event("meet", "Meet del sabado", vec![1, 9, 1, 2], 9),
                event("inventado", "Tipo raro", vec![], 3),
                event("funa", "   ", vec![], 3),
                event("anecdota", "Algo gracioso", vec![], 0),
            ],
            miembros: vec![],
        };
        let out = sanitize(result, &c);
        assert_eq!(out.eventos.len(), 2);
        assert_eq!(out.eventos[0].importancia, 5);
        assert_eq!(out.eventos[0].participantes, vec![1, 2]);
        assert_eq!(out.eventos[1].importancia, 1);
    }

    #[test]
    fn sanitize_descarta_apodos_que_no_estan_en_el_texto() {
        let c = chunk(
            "#1 Ana: le dicen el flaco a Beto\n#2 Beto: jaja",
            vec![1, 2],
        );
        let result = ChunkResult {
            eventos: vec![],
            miembros: vec![RawMember {
                id: 2,
                apodos: vec!["El Flaco".into(), "El Inventado".into(), "x".into()],
                hechos: vec!["Le dicen flaco".into()],
            }],
        };
        let out = sanitize(result, &c);
        assert_eq!(out.miembros.len(), 1);
        assert_eq!(out.miembros[0].apodos, vec!["El Flaco".to_string()]);
    }

    #[test]
    fn sanitize_ignora_miembros_que_no_hablan_en_el_tramo() {
        let c = chunk("#1 Ana: hola", vec![1]);
        let result = ChunkResult {
            eventos: vec![],
            miembros: vec![
                RawMember {
                    id: 7,
                    apodos: vec![],
                    hechos: vec!["no deberia estar".into()],
                },
                RawMember {
                    id: 1,
                    apodos: vec![],
                    hechos: vec![],
                },
            ],
        };
        assert!(sanitize(result, &c).miembros.is_empty());
    }

    #[test]
    fn sanitize_fusiona_miembros_repetidos() {
        let c = chunk("#1 Ana: hola", vec![1]);
        let m = |h: &str| RawMember {
            id: 1,
            apodos: vec![],
            hechos: vec![h.into()],
        };
        let out = sanitize(
            ChunkResult {
                eventos: vec![],
                miembros: vec![m("a"), m("b")],
            },
            &c,
        );
        assert_eq!(out.miembros.len(), 1);
        assert_eq!(out.miembros[0].hechos.len(), 2);
    }

    #[test]
    fn el_resultado_tolera_campos_ausentes() {
        let parsed: ChunkResult = serde_json::from_str(r#"{"eventos": []}"#).unwrap();
        assert!(parsed.miembros.is_empty());
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("memoria-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn el_progreso_se_reanuda_y_valida_la_configuracion() {
        let path = temp_path("progreso.jsonl");
        let _ = std::fs::remove_file(&path);
        let c = chunk("#1 Ana: hola", vec![1]);

        {
            let mut p = Progress::open(&path, "cfg-a", false).unwrap();
            assert!(!p.is_done(&c));
            p.record(ProgressEntry {
                chunk: 0,
                start_ts: 100,
                end_ts: 200,
                result: ChunkResult::default(),
            })
            .unwrap();
        }

        // Una línea cortada por una interrupción no rompe la reanudación.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            write!(f, "{{\"chunk\": 1, \"start_").unwrap();
        }

        let p = Progress::open(&path, "cfg-a", false).unwrap();
        assert!(p.is_done(&c));
        assert_eq!(p.done.len(), 1);
        drop(p);

        assert!(Progress::open(&path, "cfg-b", false).is_err());
        let p = Progress::open(&path, "cfg-b", true).unwrap();
        assert!(p.done.is_empty());
        let _ = std::fs::remove_file(&path);
    }
}
