//! Cómo se lleva una persona con cada miembro, y qué cosas de su perfil no cuadran entre sí.

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

use super::{
    chunk::prompt_name,
    export::{ChatMessage, Speaker},
    extract::is_off_limits_joke,
    ollama::OllamaClient,
    species::normalize,
};

/// Miembros con los que se analiza la relación.
const TOP_MEMBERS: usize = 6;
const LINES_PER_MEMBER: usize = 30;
const LINE_CHARS: usize = 220;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exchange {
    /// Respuestas de la persona a este miembro y al revés.
    pub sent: usize,
    pub received: usize,
    pub reactions: usize,
    /// Posiciones en `messages` de los intercambios con texto.
    pub lines: Vec<usize>,
}

impl Exchange {
    /// Responder es interactuar de verdad; reaccionar pesa menos.
    fn weight(&self) -> usize {
        (self.sent + self.received) * 3 + self.reactions
    }
}

/// Miembros con los que más interactúa, del más cercano al menos.
pub fn exchanges(
    messages: &[ChatMessage],
    speakers: &[Speaker],
    target: usize,
) -> Vec<(usize, Exchange)> {
    let by_id: HashMap<i64, &ChatMessage> = messages.iter().map(|m| (m.id, m)).collect();
    let index: HashMap<i64, usize> = speakers
        .iter()
        .enumerate()
        .map(|(i, s)| (s.telegram_id, i))
        .collect();
    let target_id = speakers[target].telegram_id;
    let mut map: HashMap<usize, Exchange> = HashMap::new();
    for (i, m) in messages.iter().enumerate() {
        if m.speaker == target {
            for who in m.reactors.iter().filter_map(|id| index.get(id)) {
                map.entry(*who).or_default().reactions += 1;
            }
        } else if m.reactors.contains(&target_id) {
            map.entry(m.speaker).or_default().reactions += 1;
        }
        let Some(parent) = m.reply_to.and_then(|id| by_id.get(&id)) else {
            continue;
        };
        if m.speaker == target && parent.speaker != target {
            let e = map.entry(parent.speaker).or_default();
            e.sent += 1;
            e.lines.push(i);
        } else if parent.speaker == target && m.speaker != target {
            let e = map.entry(m.speaker).or_default();
            e.received += 1;
            e.lines.push(i);
        }
    }
    map.remove(&target);
    let mut out: Vec<(usize, Exchange)> = map.into_iter().collect();
    out.sort_by_key(|(i, e)| (std::cmp::Reverse(e.weight()), *i));
    out.truncate(TOP_MEMBERS);
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct Relationship {
    pub with: String,
    pub how: String,
    pub sent: usize,
    pub received: usize,
    pub reactions: usize,
}

const RELATION_PROMPT: &str = "\
Describes como se lleva PERSONA con OTRO, dos amigos de un grupo furro donde todos se molestan con \
insultos cariñosos: eso es confianza, no enemistad. Ambos son animales antropomorfos, nunca \
humanos. Usa SOLO las lineas. En `como`: una frase de maximo 20 palabras, concreta (de que hablan, \
que hacen juntos, con que se molestan), sin repetir los nombres. Si las lineas no dicen nada claro, \
dejala vacia. No menciones sexo, salud, dinero ni depresion.";

pub async fn relationships(
    client: &OllamaClient,
    messages: &[ChatMessage],
    speakers: &[Speaker],
    target: usize,
) -> Vec<Relationship> {
    let by_id: HashMap<i64, &ChatMessage> = messages.iter().map(|m| (m.id, m)).collect();
    let schema = json!({
        "type": "object", "required": ["como"],
        "properties": { "como": { "type": "string" } }
    });
    #[derive(Deserialize)]
    struct Out {
        como: String,
    }
    let mut out = Vec::new();
    for (member, exchange) in exchanges(messages, speakers, target) {
        let name = prompt_name(&speakers[member].name);
        let label = |i: usize| if i == target { "PERSONA" } else { "OTRO" };
        let useful: Vec<&ChatMessage> = exchange
            .lines
            .iter()
            .map(|&i| &messages[i])
            .filter(|m| m.text.split_whitespace().count() >= 3)
            .collect();
        let step = useful.len().div_ceil(LINES_PER_MEMBER).max(1);
        let lines: String = useful
            .iter()
            .step_by(step)
            .map(|m| {
                let text: String = m.text.chars().take(LINE_CHARS).collect();
                let quoted = m
                    .reply_to
                    .and_then(|id| by_id.get(&id))
                    .map(|p| {
                        let q: String = p.text.chars().take(100).collect();
                        format!(" (responde a {}: «{q}»)", label(p.speaker))
                    })
                    .unwrap_or_default();
                format!("{}{quoted}: {text}\n", label(m.speaker))
            })
            .collect();
        let how = if lines.is_empty() {
            String::new()
        } else {
            client
                .chat_json(
                    RELATION_PROMPT,
                    &format!("OTRO se llama {name}.\n\n{lines}"),
                    &schema,
                    0.2,
                    300,
                )
                .await
                .and_then(|raw| Ok(serde_json::from_str::<Out>(&raw)?.como))
                .unwrap_or_default()
        };
        let me = prompt_name(&speakers[target].name);
        let how = how.trim().replace("PERSONA", &me).replace("OTRO", &name);
        let how = how.as_str();
        let how = if is_off_limits_joke(how) || normalize(how).contains(" human") {
            String::new()
        } else {
            how.chars().take(200).collect()
        };
        out.push(Relationship {
            with: speakers[member].name.clone(),
            how,
            sent: exchange.sent,
            received: exchange.received,
            reactions: exchange.reactions,
        });
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct Contradiction {
    pub first: String,
    pub second: String,
    pub question: String,
}

const CONTRADICTION_PROMPT: &str = "\
Recibes datos numerados del perfil de una persona de un grupo de amigos furros. Busca parejas que \
NO pueden ser ciertas a la vez o que es raro que esten juntas (dos edades distintas, le gusta y no \
le gusta lo mismo, dos ocupaciones). Ser bromista y amable, o tener varios gustos, NO es \
contradiccion. Por cada pareja: `a` y `b` (sus numeros) y `pregunta`, una pregunta corta y amistosa \
que se le podria hacer a la persona para aclararlo. Lo normal es que NO haya ninguna: lista vacia.";

const VERIFY_PROMPT: &str = "\
Recibes dos datos sobre la misma persona. Responde si pueden ser ciertos los dos a la vez. Que le \
gusten dos juegos o cosas distintas, o que tenga dos rasgos de caracter, SI puede ser. Solo \
responde false si uno niega al otro (dos edades, le gusta y odia lo mismo).";

#[derive(Debug, Deserialize)]
struct Pair {
    a: usize,
    b: usize,
    pregunta: String,
}

fn pairs_to_contradictions(pairs: Vec<Pair>, facts: &[String]) -> Vec<Contradiction> {
    pairs
        .into_iter()
        .filter(|p| p.a != p.b && !p.pregunta.trim().is_empty() && !is_off_limits_joke(&p.pregunta))
        .filter_map(|p| {
            Some(Contradiction {
                first: facts.get(p.a)?.clone(),
                second: facts.get(p.b)?.clone(),
                question: p.pregunta.trim().chars().take(200).collect(),
            })
        })
        .take(5)
        .collect()
}

pub async fn contradictions(client: &OllamaClient, facts: &[String]) -> Vec<Contradiction> {
    let schema = json!({
        "type": "object", "required": ["parejas"],
        "properties": { "parejas": { "type": "array", "maxItems": 5, "items": {
            "type": "object", "required": ["a", "b", "pregunta"],
            "properties": {
                "a": { "type": "integer" }, "b": { "type": "integer" },
                "pregunta": { "type": "string" }
            }
        }}}
    });
    #[derive(Deserialize)]
    struct Out {
        parejas: Vec<Pair>,
    }
    let list: String = facts
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{i}. {f}\n"))
        .collect();
    let found = client
        .chat_json(CONTRADICTION_PROMPT, &list, &schema, 0.1, 1024)
        .await
        .and_then(|raw| Ok(serde_json::from_str::<Out>(&raw)?))
        .map(|o| pairs_to_contradictions(o.parejas, facts))
        .unwrap_or_else(|_| {
            println!("  no se pudieron buscar contradicciones");
            Vec::new()
        });

    #[derive(Deserialize)]
    struct Check {
        pueden_ser_ciertos: bool,
    }
    let check = json!({
        "type": "object", "required": ["pueden_ser_ciertos"],
        "properties": { "pueden_ser_ciertos": { "type": "boolean" } }
    });
    let mut confirmed = Vec::new();
    for c in found {
        let user = format!("A: {}\nB: {}", c.first, c.second);
        let compatible = client
            .chat_json(VERIFY_PROMPT, &user, &check, 0.0, 100)
            .await
            .and_then(|raw| Ok(serde_json::from_str::<Check>(&raw)?.pueden_ser_ciertos))
            // Ante un fallo se descarta: mejor callar que preguntar tonterías.
            .unwrap_or(true);
        if !compatible {
            confirmed.push(c);
        }
    }
    confirmed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speaker(id: i64) -> Speaker {
        Speaker {
            telegram_id: id,
            name: format!("m{id}"),
            aliases: vec![format!("m{id}")],
            message_count: 1,
        }
    }

    #[test]
    fn las_relaciones_salen_de_respuestas_y_reacciones() {
        let speakers = vec![speaker(1), speaker(2), speaker(3)];
        let msg = |id: i64, who: usize, reply_to: Option<i64>, reactors: Vec<i64>| ChatMessage {
            id,
            speaker: who,
            reply_to,
            reactors,
            text: "hola".into(),
            ..Default::default()
        };
        let messages = vec![
            msg(1, 0, None, vec![3]),
            msg(2, 1, Some(1), vec![]),
            msg(3, 0, Some(2), vec![]),
        ];
        let out = exchanges(&messages, &speakers, 0);
        assert_eq!(out[0].0, 1);
        assert_eq!((out[0].1.sent, out[0].1.received), (1, 1));
        assert_eq!((out[1].0, out[1].1.reactions), (2, 1));
    }

    #[test]
    fn una_contradiccion_necesita_dos_datos_reales() {
        let facts = vec!["tiene 16".to_string(), "va en septimo semestre".to_string()];
        let pair = |a, b| Pair {
            a,
            b,
            pregunta: "Cuantos años tienes?".into(),
        };
        let out = pairs_to_contradictions(vec![pair(0, 1), pair(0, 0), pair(1, 9)], &facts);
        assert_eq!(out.len(), 1);
    }
}
