//! Convierte los mensajes limpios en tramos de texto de tamaño controlado para el LLM.
//!
//! Cada línea es `#<id> <nombre>: <texto>`. El `#id` es el índice del hablante: el modelo lo usa
//! para señalar a los miembros, así no hay que adivinar quién es quién por el nombre (muchos usan
//! símbolos Unicode que los modelos pequeños transcriben mal).

use super::export::{ChatMessage, Speaker};

/// Ráfagas del mismo autor separadas por menos de esto se unen en una sola línea.
const BURST_SECS: i64 = 90;
/// Un tramo con menos texto que esto no tiene señal suficiente para llamar al modelo.
const MIN_CHUNK_CHARS: usize = 400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkConfig {
    /// Silencio que corta un tramo.
    pub gap_secs: i64,
    /// Tamaño máximo del texto de un tramo (~3,3 caracteres por token en español).
    pub max_chars: usize,
    /// Mensajes con menos palabras se descartan (risas, "xd", "si"...).
    pub min_words: usize,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            gap_secs: 3 * 3600,
            max_chars: 12_000,
            min_words: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub index: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub text: String,
    /// Índices (en `Corpus::speakers`) de quienes hablan en el tramo.
    pub speakers: Vec<usize>,
    /// Nombre (como aparece en el texto del tramo) de cada uno de `speakers`, en el mismo orden.
    pub names: Vec<String>,
    pub message_count: usize,
}

/// Nombre apto para el prompt: conserva letras latinas, números y separadores simples y descarta
/// símbolos decorativos. Si no queda nada, `miembro`.
pub fn prompt_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| {
            (c.is_alphanumeric() && (*c as u32) < 0x250) || matches!(c, ' ' | '_' | '-' | '.')
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        "miembro".to_string()
    } else {
        cleaned
    }
}

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

struct Line {
    speaker: usize,
    first_ts: i64,
    last_ts: i64,
    text: String,
}

impl Line {
    fn render(&self, speakers: &[Speaker]) -> String {
        format!(
            "#{} {}: {}",
            self.speaker,
            prompt_name(&speakers[self.speaker].name),
            self.text
        )
    }
}

pub fn build_chunks(
    messages: &[ChatMessage],
    speakers: &[Speaker],
    cfg: &ChunkConfig,
) -> Vec<Chunk> {
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut lines: Vec<Line> = Vec::new();
    let mut chars = 0usize;
    let mut count = 0usize;
    let mut last_ts: Option<i64> = None;

    let mut flush = |lines: &mut Vec<Line>, chars: &mut usize, count: &mut usize| {
        if lines.is_empty() {
            return;
        }
        let text = lines
            .iter()
            .map(|l| l.render(speakers))
            .collect::<Vec<_>>()
            .join("\n");
        if text.chars().count() >= MIN_CHUNK_CHARS {
            let mut who: Vec<usize> = lines.iter().map(|l| l.speaker).collect();
            who.sort_unstable();
            who.dedup();
            chunks.push(Chunk {
                index: chunks.len(),
                start_ts: lines[0].first_ts,
                end_ts: lines[lines.len() - 1].last_ts,
                text,
                names: who
                    .iter()
                    .map(|&i| prompt_name(&speakers[i].name))
                    .collect(),
                speakers: who,
                message_count: *count,
            });
        }
        lines.clear();
        *chars = 0;
        *count = 0;
    };

    for msg in messages {
        if word_count(&msg.text) < cfg.min_words {
            continue;
        }

        // Silencio largo: nuevo tramo.
        if last_ts.is_some_and(|t| msg.ts - t > cfg.gap_secs) {
            flush(&mut lines, &mut chars, &mut count);
        }
        last_ts = Some(msg.ts);

        // Ráfaga del mismo autor: se une a la línea anterior.
        if let Some(prev) = lines.last_mut() {
            if prev.speaker == msg.speaker && msg.ts - prev.last_ts <= BURST_SECS {
                if prev.text.ends_with(&msg.text) {
                    // Repetición exacta consecutiva: se ignora.
                    prev.last_ts = msg.ts;
                    count += 1;
                    continue;
                }
                prev.text.push_str(" / ");
                prev.text.push_str(&msg.text);
                prev.last_ts = msg.ts;
                chars += msg.text.chars().count() + 3;
                count += 1;
                continue;
            }
        }

        let line_len = msg.text.chars().count() + 12;
        if chars + line_len > cfg.max_chars {
            flush(&mut lines, &mut chars, &mut count);
        }
        lines.push(Line {
            speaker: msg.speaker,
            first_ts: msg.ts,
            last_ts: msg.ts,
            text: msg.text.clone(),
        });
        chars += line_len;
        count += 1;
    }
    flush(&mut lines, &mut chars, &mut count);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speaker(id: i64, name: &str) -> Speaker {
        Speaker {
            telegram_id: id,
            name: name.to_string(),
            aliases: vec![name.to_string()],
            message_count: 0,
        }
    }

    fn msg(ts: i64, speaker: usize, text: &str) -> ChatMessage {
        ChatMessage {
            ts,
            speaker,
            text: text.to_string(),
            ..Default::default()
        }
    }

    fn long(prefix: &str) -> String {
        format!("{prefix} {}", "palabra ".repeat(30).trim())
    }

    #[test]
    fn prompt_name_descarta_simbolos_decorativos() {
        assert_eq!(prompt_name("Lobito"), "Lobito");
        assert_eq!(prompt_name("Tejon🦊🐰"), "Tejon");
        assert_eq!(prompt_name("ᴢᴏʀʀᴏ"), "miembro");
        assert_eq!(prompt_name("𝙲𝙾𝙼𝙴𝚃𝙰"), "miembro");
        assert_eq!(prompt_name("José María"), "José María");
    }

    #[test]
    fn descarta_mensajes_cortos() {
        let speakers = vec![speaker(1, "Ana")];
        let messages = vec![
            msg(0, 0, "xd"),
            msg(10, 0, "jajaja si"),
            msg(20, 0, &long("hola")),
            msg(30, 0, &long("otra")),
        ];
        let chunks = build_chunks(&messages, &speakers, &ChunkConfig::default());
        assert_eq!(chunks.len(), 1);
        assert!(!chunks[0].text.contains("xd"));
        assert!(chunks[0].text.starts_with("#0 Ana: hola"));
    }

    #[test]
    fn corta_por_silencio_largo() {
        let speakers = vec![speaker(1, "Ana")];
        let messages = vec![
            msg(0, 0, &long("a")),
            msg(100, 0, &long("b")),
            msg(100 + 4 * 3600, 0, &long("c")),
            msg(200 + 4 * 3600, 0, &long("d")),
        ];
        let chunks = build_chunks(&messages, &speakers, &ChunkConfig::default());
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].index, 0);
        assert_eq!(chunks[1].index, 1);
        assert!(chunks[1].start_ts > chunks[0].end_ts);
    }

    #[test]
    fn corta_por_tamano() {
        let speakers = vec![speaker(1, "Ana"), speaker(2, "Beto")];
        let cfg = ChunkConfig {
            max_chars: 1_000,
            ..ChunkConfig::default()
        };
        // Alterna autores para que no se unan en ráfagas.
        let messages: Vec<_> = (0..30)
            .map(|i| msg(i * 200, (i % 2) as usize, &long(&format!("m{i}"))))
            .collect();
        let chunks = build_chunks(&messages, &speakers, &cfg);
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(c.text.chars().count() <= 1_000 + 300);
        }
    }

    #[test]
    fn une_rafagas_del_mismo_autor() {
        let speakers = vec![speaker(1, "Ana")];
        let messages = vec![
            msg(0, 0, &long("uno")),
            msg(5, 0, &long("dos")),
            msg(9, 0, &long("tres")),
        ];
        let chunks = build_chunks(&messages, &speakers, &ChunkConfig::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text.lines().count(), 1);
        assert_eq!(chunks[0].message_count, 3);
        assert!(chunks[0].text.contains(" / "));
    }

    #[test]
    fn ignora_repeticiones_exactas_consecutivas() {
        let speakers = vec![speaker(1, "Ana"), speaker(2, "Beto")];
        let t = long("spam");
        // Ana repite lo mismo cuatro veces seguidas; Beto responde (así el tramo tiene texto
        // suficiente para no descartarse por pequeño).
        let messages = vec![
            msg(0, 0, &t),
            msg(2, 0, &t),
            msg(4, 0, &t),
            msg(6, 0, &t),
            msg(100, 1, &long("respuesta de beto")),
        ];
        let chunks = build_chunks(&messages, &speakers, &ChunkConfig::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text.matches("spam").count(), 1);
    }

    #[test]
    fn tramos_demasiado_pequenos_se_descartan() {
        let speakers = vec![speaker(1, "Ana")];
        let messages = vec![msg(0, 0, "hola que tal")];
        assert!(build_chunks(&messages, &speakers, &ChunkConfig::default()).is_empty());
    }

    #[test]
    fn registra_hablantes_del_tramo() {
        let speakers = vec![speaker(1, "Ana"), speaker(2, "Beto"), speaker(3, "Cami")];
        let messages = vec![
            msg(0, 2, &long("x")),
            msg(100, 0, &long("y")),
            msg(200, 2, &long("z")),
        ];
        let chunks = build_chunks(&messages, &speakers, &ChunkConfig::default());
        assert_eq!(chunks[0].speakers, vec![0, 2]);
    }
}
