//! Reducción: de miles de resultados por tramo a unos cientos de recuerdos y un perfil por miembro.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::{
    export::Speaker,
    extract::{strip_sensitive_sentences, ProgressEntry, RawEvent},
    ollama::OllamaClient,
};

/// Dos menciones del mismo evento deben estar a menos de esto para fusionarse.
const MERGE_WINDOW_SECS: i64 = 3 * 24 * 3600;
const MAX_FACTS_PER_MEMBER: usize = 400;
const FACTS_IN_PROFILE_PROMPT: usize = 50;
const PROFILE_MAX_WORDS: usize = 120;
const MIN_PROFILE_WORDS: usize = 8;

// ---------------------------------------------------------------------------------------------
// Formato de salida (memory.json)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryFile {
    pub version: u32,
    pub generated_at: String,
    pub source: SourceInfo,
    pub members: Vec<MemberOut>,
    pub memories: Vec<MemoryOut>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceInfo {
    pub months: u32,
    pub from: String,
    pub to: String,
    pub messages: usize,
    pub chunks: usize,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberOut {
    /// Id de Telegram del usuario.
    pub telegram_id: i64,
    pub name: String,
    pub aliases: Vec<String>,
    pub nicknames: Vec<String>,
    pub message_count: usize,
    /// `None` si el miembro habla poco o no hay datos suficientes.
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryOut {
    pub kind: String,
    pub title: String,
    pub detail: String,
    /// `YYYY-MM-DD` del primer tramo donde apareció.
    pub date: String,
    pub importance: u8,
    /// Ids de Telegram.
    pub participants: Vec<i64>,
    /// En cuántos tramos apareció (más menciones, más relevante).
    pub mentions: u32,
}

// ---------------------------------------------------------------------------------------------
// Eventos
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedEvent {
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub first_ts: i64,
    pub last_ts: i64,
    pub importance: i64,
    /// Índices de `Corpus::speakers`.
    pub participants: BTreeSet<usize>,
    pub mentions: u32,
    tokens: HashSet<String>,
}

fn title_tokens(title: &str) -> HashSet<String> {
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_string)
        .collect()
}

fn same_event(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    let min = a.len().min(b.len());
    if min == 0 {
        return false;
    }
    let inter = a.intersection(b).count();
    inter >= min.min(2) && inter as f32 / min as f32 >= 0.6
}

fn merge_into(target: &mut MergedEvent, ts: i64, e: &RawEvent) {
    target.mentions += 1;
    target.last_ts = target.last_ts.max(ts);
    target.importance = target.importance.max(e.importancia);
    target
        .participants
        .extend(e.participantes.iter().map(|&p| p as usize));
    if e.detalle.chars().count() > target.detail.chars().count() {
        target.detail = e.detalle.clone();
    }
    target.tokens.extend(title_tokens(&e.titulo));
}

/// Fusiona los eventos repetidos entre tramos (mismo tipo, fechas cercanas y títulos parecidos),
/// descarta los de poca importancia y se queda con los `max_memories` más relevantes.
pub fn merge_events(
    entries: &[ProgressEntry],
    min_importance: i64,
    max_memories: usize,
) -> Vec<MergedEvent> {
    let mut ordered: Vec<&ProgressEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.start_ts);

    let mut merged: Vec<MergedEvent> = Vec::new();
    for entry in ordered {
        for e in &entry.result.eventos {
            if e.importancia < min_importance {
                continue;
            }
            let tokens = title_tokens(&e.titulo);
            let found = merged.iter_mut().find(|m| {
                m.kind == e.tipo
                    && entry.start_ts - m.last_ts <= MERGE_WINDOW_SECS
                    && same_event(&m.tokens, &tokens)
            });
            match found {
                Some(existing) => merge_into(existing, entry.start_ts, e),
                None => merged.push(MergedEvent {
                    kind: e.tipo.clone(),
                    title: e.titulo.clone(),
                    detail: e.detalle.clone(),
                    first_ts: entry.start_ts,
                    last_ts: entry.start_ts,
                    importance: e.importancia,
                    participants: e.participantes.iter().map(|&p| p as usize).collect(),
                    mentions: 1,
                    tokens,
                }),
            }
        }
    }

    merged.sort_by(|a, b| {
        b.importance
            .cmp(&a.importance)
            .then(b.mentions.cmp(&a.mentions))
            .then(a.first_ts.cmp(&b.first_ts))
    });
    merged.truncate(max_memories);
    merged.sort_by_key(|m| m.first_ts);
    merged
}

// ---------------------------------------------------------------------------------------------
// Miembros
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberFacts {
    pub facts: Vec<String>,
    /// Apodos confirmados (aparecen en al menos `min_nickname_chunks` tramos distintos).
    pub nicknames: Vec<String>,
}

fn fact_key(fact: &str) -> HashSet<String> {
    fact.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_string)
        .collect()
}

/// Hecho, sus palabras clave y en cuántas menciones apareció (una broma suelta aparece una vez;
/// lo que de verdad es de la persona se repite en varios tramos).
type FactEntry = (String, HashSet<String>, usize);

/// Posición de un hecho ya guardado que dice casi lo mismo.
fn find_similar_fact(existing: &[FactEntry], key: &HashSet<String>) -> Option<usize> {
    existing.iter().position(|(_, other, _)| {
        let inter = key.intersection(other).count();
        let union = key.len() + other.len() - inter;
        union > 0 && inter as f32 / union as f32 >= 0.5
    })
}

/// Junta, por hablante, los hechos sin repeticiones y los apodos que se confirman en varios tramos.
pub fn aggregate_members(
    entries: &[ProgressEntry],
    speaker_count: usize,
    min_nickname_chunks: usize,
) -> Vec<MemberFacts> {
    let mut ordered: Vec<&ProgressEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.start_ts);

    let mut facts: Vec<Vec<FactEntry>> = vec![Vec::new(); speaker_count];
    // hablante -> apodo en minúsculas -> (forma original, tramos donde aparece)
    let mut nick_chunks: Vec<HashMap<String, (String, HashSet<usize>)>> =
        vec![HashMap::new(); speaker_count];

    for entry in ordered {
        for m in &entry.result.miembros {
            let Ok(idx) = usize::try_from(m.id) else {
                continue;
            };
            if idx >= speaker_count {
                continue;
            }
            for fact in &m.hechos {
                let key = fact_key(fact);
                if key.is_empty() {
                    continue;
                }
                match find_similar_fact(&facts[idx], &key) {
                    Some(pos) => facts[idx][pos].2 += 1,
                    None if facts[idx].len() < MAX_FACTS_PER_MEMBER => {
                        facts[idx].push((fact.clone(), key, 1));
                    }
                    None => {}
                }
            }
            for nick in &m.apodos {
                let slot = nick_chunks[idx]
                    .entry(nick.to_lowercase())
                    .or_insert_with(|| (nick.clone(), HashSet::new()));
                slot.1.insert(entry.chunk);
            }
        }
    }

    facts
        .into_iter()
        .zip(nick_chunks)
        .map(|(mut f, nicks)| {
            // Primero lo que se repite (orden estable: a igual cantidad, el más antiguo antes).
            f.sort_by_key(|e| std::cmp::Reverse(e.2));
            let mut nicknames: Vec<(String, usize)> = nicks
                .into_values()
                .filter(|(_, chunks)| chunks.len() >= min_nickname_chunks)
                .map(|(name, chunks)| (name, chunks.len()))
                .collect();
            nicknames.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            MemberFacts {
                facts: f.into_iter().map(|(text, _, _)| text).collect(),
                nicknames: nicknames.into_iter().map(|(n, _)| n).collect(),
            }
        })
        .collect()
}

/// Recorta a `max_words` palabras, intentando terminar en una oración completa.
pub fn trim_words(text: &str, max_words: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= max_words {
        return words.join(" ");
    }
    let joined = words[..max_words].join(" ");
    match joined.rfind(['.', '!', '?']) {
        Some(pos) if pos >= joined.len() / 3 => joined[..=pos].to_string(),
        _ => joined,
    }
}

const PROFILE_SYSTEM_PROMPT: &str = "\
Escribes fichas breves de miembros de un grupo de la comunidad furry de Medellin para que un bot \
recuerde quien es cada quien. Recibes una lista de datos sobre una persona, sacados de su chat. \
Escribe un perfil de hasta 120 palabras, en espanol, en tercera persona y tono neutro. Usa SOLO \
los datos dados: no inventes ni completes. Si hay pocos datos, escribe menos. Junta lo repetido. \
Los datos mas importantes van primero. Solo rasgos propios de la persona (especie o fursona, \
gustos, oficio, edad, ciudad, rol en el grupo, relaciones claras); no escribas que 'habla sobre' \
temas de conversacion. Ignora lo que suene a broma o a chiste interno y no lo afirmes como hecho. \
No incluyas telefonos, direcciones, documentos, orientacion o actividad sexual, salud, problemas \
emocionales, dinero ni delitos. Si los datos no describen a la persona, deja `perfil` vacio. \
Responde solo JSON.";

/// Genera el perfil de un miembro a partir de sus hechos.
pub async fn generate_profile(
    client: &OllamaClient,
    name: &str,
    member: &MemberFacts,
) -> anyhow::Result<String> {
    // `facts` ya viene ordenado: primero los que se repiten en más tramos.
    let facts = &member.facts[..member.facts.len().min(FACTS_IN_PROFILE_PROMPT)];
    let mut user = format!("Miembro: {name}\n");
    if !member.nicknames.is_empty() {
        user.push_str(&format!("Apodos: {}\n", member.nicknames.join(", ")));
    }
    user.push_str("Datos:\n");
    for f in facts {
        user.push_str(&format!("- {f}\n"));
    }

    let schema = json!({
        "type": "object",
        "required": ["perfil"],
        "properties": { "perfil": { "type": "string" } }
    });
    let raw = client
        .chat_json(PROFILE_SYSTEM_PROMPT, &user, &schema, 0.2, 600)
        .await?;
    #[derive(Deserialize)]
    struct Out {
        perfil: String,
    }
    let out: Out = serde_json::from_str(&raw)?;
    // Segunda capa: aunque el modelo ignore el prompt, no se guarda nada sensible ni de relleno.
    let profile = strip_sensitive_sentences(&trim_words(&out.perfil, PROFILE_MAX_WORDS + 20));
    // Una ficha de pocas palabras ("X es un miembro del grupo.") no dice nada útil.
    Ok(if profile.split_whitespace().count() < MIN_PROFILE_WORDS {
        String::new()
    } else {
        profile
    })
}

/// Une los datos de `Speaker` con los hechos y los perfiles ya generados.
pub fn build_member_out(
    speaker: &Speaker,
    facts: &MemberFacts,
    profile: Option<String>,
) -> MemberOut {
    MemberOut {
        telegram_id: speaker.telegram_id,
        name: speaker.name.clone(),
        aliases: speaker.aliases.clone(),
        nicknames: facts.nicknames.clone(),
        message_count: speaker.message_count,
        profile,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::extract::{ChunkResult, RawMember};

    fn ev(tipo: &str, titulo: &str, detalle: &str, imp: i64, who: Vec<i64>) -> RawEvent {
        RawEvent {
            tipo: tipo.into(),
            titulo: titulo.into(),
            detalle: detalle.into(),
            participantes: who,
            importancia: imp,
        }
    }

    fn entry(
        chunk: usize,
        ts: i64,
        eventos: Vec<RawEvent>,
        miembros: Vec<RawMember>,
    ) -> ProgressEntry {
        ProgressEntry {
            chunk,
            start_ts: ts,
            end_ts: ts + 100,
            result: ChunkResult { eventos, miembros },
        }
    }

    const DAY: i64 = 24 * 3600;

    #[test]
    fn fusiona_el_mismo_evento_mencionado_en_varios_tramos() {
        let entries = vec![
            entry(
                0,
                0,
                vec![ev(
                    "meet",
                    "Meet de Halloween en el parque",
                    "corto",
                    3,
                    vec![1],
                )],
                vec![],
            ),
            entry(
                1,
                DAY,
                vec![ev(
                    "meet",
                    "Meet Halloween parque Explora",
                    "mas detalle aqui",
                    5,
                    vec![2],
                )],
                vec![],
            ),
            entry(
                2,
                2 * DAY,
                vec![ev("meet", "Meet de Halloween", "x", 4, vec![1, 3])],
                vec![],
            ),
        ];
        let merged = merge_events(&entries, 3, 100);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].mentions, 3);
        assert_eq!(merged[0].importance, 5);
        assert_eq!(merged[0].detail, "mas detalle aqui");
        assert_eq!(merged[0].participants.len(), 3);
        assert_eq!(merged[0].first_ts, 0);
    }

    #[test]
    fn no_fusiona_tipos_distintos_ni_fechas_lejanas() {
        let entries = vec![
            entry(
                0,
                0,
                vec![ev("meet", "Meet de Halloween parque", "a", 4, vec![])],
                vec![],
            ),
            entry(
                1,
                DAY,
                vec![ev("funa", "Meet de Halloween parque", "b", 4, vec![])],
                vec![],
            ),
            entry(
                2,
                30 * DAY,
                vec![ev("meet", "Meet de Halloween parque", "c", 4, vec![])],
                vec![],
            ),
        ];
        assert_eq!(merge_events(&entries, 3, 100).len(), 3);
    }

    #[test]
    fn descarta_poca_importancia_y_respeta_el_maximo() {
        let entries = vec![
            entry(
                0,
                0,
                vec![ev("meet", "Reunion pequena sabado", "a", 2, vec![])],
                vec![],
            ),
            entry(
                1,
                10 * DAY,
                vec![ev("meet", "Reunion grande mensual", "b", 4, vec![])],
                vec![],
            ),
            entry(
                2,
                20 * DAY,
                vec![ev("actividad", "Torneo de juegos online", "c", 5, vec![])],
                vec![],
            ),
        ];
        let merged = merge_events(&entries, 3, 100);
        assert_eq!(merged.len(), 2);
        let top = merge_events(&entries, 3, 1);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].importance, 5);
    }

    #[test]
    fn el_resultado_final_va_en_orden_cronologico() {
        let entries = vec![
            entry(
                0,
                5 * DAY,
                vec![ev("meet", "Primera reunion importante", "a", 5, vec![])],
                vec![],
            ),
            entry(
                1,
                40 * DAY,
                vec![ev("actividad", "Segunda actividad grande", "b", 4, vec![])],
                vec![],
            ),
        ];
        let merged = merge_events(&entries, 3, 10);
        assert!(merged[0].first_ts < merged[1].first_ts);
    }

    fn member(id: i64, apodos: &[&str], hechos: &[&str]) -> RawMember {
        RawMember {
            id,
            apodos: apodos.iter().map(|s| s.to_string()).collect(),
            hechos: hechos.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn agrega_hechos_sin_repetir() {
        let entries = vec![
            entry(
                0,
                0,
                vec![],
                vec![member(
                    0,
                    &[],
                    &["Le gusta el cafe negro", "Mide 1.80 metros"],
                )],
            ),
            entry(
                1,
                DAY,
                vec![],
                vec![member(
                    0,
                    &[],
                    &["Le gusta mucho el cafe negro", "Es fotografo"],
                )],
            ),
        ];
        let agg = aggregate_members(&entries, 2, 2);
        assert_eq!(agg[0].facts.len(), 3);
        assert!(agg[1].facts.is_empty());
    }

    #[test]
    fn solo_confirma_apodos_vistos_en_varios_tramos() {
        let entries = vec![
            entry(0, 0, vec![], vec![member(0, &["El Flaco", "Chispas"], &[])]),
            entry(1, DAY, vec![], vec![member(0, &["el flaco"], &[])]),
            entry(1, DAY, vec![], vec![member(0, &["el flaco"], &[])]),
        ];
        let agg = aggregate_members(&entries, 1, 2);
        assert_eq!(agg[0].nicknames, vec!["El Flaco".to_string()]);
        assert_eq!(aggregate_members(&entries, 1, 1)[0].nicknames.len(), 2);
    }

    #[test]
    fn ignora_ids_fuera_de_rango() {
        let entries = vec![entry(
            0,
            0,
            vec![],
            vec![
                member(9, &[], &["algo distinto"]),
                member(-1, &[], &["otro"]),
            ],
        )];
        let agg = aggregate_members(&entries, 2, 1);
        assert!(agg.iter().all(|m| m.facts.is_empty()));
    }

    #[test]
    fn los_hechos_que_se_repiten_van_primero() {
        let entries = vec![
            entry(
                0,
                0,
                vec![],
                vec![member(
                    0,
                    &[],
                    &["Chiste suelto sobre un pollo", "Es fotografo profesional"],
                )],
            ),
            entry(
                1,
                DAY,
                vec![],
                vec![member(0, &[], &["Trabaja como fotografo profesional"])],
            ),
            entry(
                2,
                2 * DAY,
                vec![],
                vec![member(0, &[], &["Es fotografo profesional de eventos"])],
            ),
        ];
        let agg = aggregate_members(&entries, 1, 2);
        assert_eq!(agg[0].facts.len(), 2);
        assert_eq!(agg[0].facts[0], "Es fotografo profesional");
        assert_eq!(agg[0].facts[1], "Chiste suelto sobre un pollo");
    }

    #[test]
    fn trim_words_corta_en_oracion_completa() {
        assert_eq!(trim_words("uno dos tres", 5), "uno dos tres");
        let t = trim_words(
            "Una frase corta. Otra frase que sigue y sigue sin parar nunca",
            6,
        );
        assert_eq!(t, "Una frase corta.");
        assert_eq!(trim_words("a b c d e f", 3), "a b c");
    }
}
