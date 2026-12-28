//! Qué contar de cada persona según lo que se pregunta, y a quién se refiere un comentario que no
//! nombra a nadie. Lógica pura sobre lo ya leído de la base.

use std::collections::HashSet;

use super::recall::normalize;

/// Una parte del perfil por la que se puede preguntar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    Species,
    Personality,
    Relations,
    Jokes,
    Meets,
    Activities,
    Tastes,
}

/// Cómo se suele preguntar por cada una (texto ya normalizado, palabras completas).
const KEYWORDS: &[(Dimension, &[&str])] = &[
    (Dimension::Species, &["especie", "fursona", "que animal"]),
    (
        Dimension::Personality,
        &["personalidad", "como es", "caracter", "se comporta"],
    ),
    (
        Dimension::Relations,
        &["se lleva", "amigos", "relacion", "con quien", "cercano"],
    ),
    (
        Dimension::Jokes,
        &[
            "chiste", "chistes", "molestan", "apodo", "apodos", "le dicen", "joden", "burlan",
        ],
    ),
    (
        Dimension::Meets,
        &["meet", "meets", "reunion", "parche", "quedada"],
    ),
    (
        Dimension::Activities,
        &[
            "actividad",
            "actividades",
            "dinamica",
            "dinamicas",
            "torneo",
        ],
    ),
    (
        Dimension::Tastes,
        &[
            "gusta", "gustan", "gustos", "favorito", "favorita", "prefiere",
        ],
    ),
];

pub fn asked(text: &str) -> Vec<Dimension> {
    let padded = format!(" {} ", normalize(text));
    KEYWORDS
        .iter()
        .filter(|(_, words)| words.iter().any(|w| padded.contains(&format!(" {w} "))))
        .map(|(d, _)| *d)
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct Fact {
    pub user_id: i64,
    pub dimension: String,
    pub text: String,
    /// El otro miembro de una relación, o la fecha de una actividad.
    pub about: String,
    /// Viene del script `perfil` y no de una conversación.
    pub imported: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Event {
    pub kind: String,
    pub title: String,
    pub date: String,
    /// (miembro, cómo participó).
    pub participants: Vec<(i64, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Knowledge {
    pub facts: Vec<Fact>,
    /// Del más reciente al más antiguo.
    pub events: Vec<Event>,
    /// Cambios anotados de cada perfil (miembro, texto), del más reciente al más antiguo.
    pub memories: Vec<(i64, String)>,
}

/// Estados que significan haber estado.
const PRESENT: &[&str] = &["organizó", "asistió", "confirmó"];
const MAX_EVENTS: usize = 6;
const MAX_RELATED: usize = 2;
/// Una palabra que sale en más perfiles que esto no identifica a nadie.
const MAX_OWNERS: usize = 2;
/// Dimensiones en las que se busca un comentario suelto.
const SEARCHABLE: &[&str] = &["apodo", "chiste", "rasgo", "gusto", "especie"];
/// Palabras de relleno de los propios perfiles y del habla diaria.
const STOPWORDS: &[&str] = &[
    "ahora",
    "alguien",
    "algo",
    "anda",
    "apodo",
    "aunque",
    "bien",
    "como",
    "cosas",
    "cuando",
    "decir",
    "dice",
    "dicen",
    "esta",
    "estan",
    "este",
    "gente",
    "grupo",
    "gusta",
    "gustan",
    "hacer",
    "juega",
    "jugar",
    "juego",
    "juegos",
    "llama",
    "llaman",
    "mailo",
    "mucho",
    "nada",
    "otro",
    "otros",
    "para",
    "pero",
    "porque",
    "quien",
    "siempre",
    "sobre",
    "solo",
    "tambien",
    "tiene",
    "todo",
    "todos",
    "veces",
    "videojuegos",
];

fn words(text: &str) -> HashSet<String> {
    normalize(text)
        .split(' ')
        .map(|w| w.strip_suffix('s').unwrap_or(w).to_string())
        .collect()
}

fn join(list: impl IntoIterator<Item = String>) -> String {
    list.into_iter().collect::<Vec<_>>().join(", ")
}

impl Knowledge {
    pub fn knows(&self, user_id: i64) -> bool {
        self.facts.iter().any(|f| f.user_id == user_id)
    }

    pub fn imported(&self, user_id: i64) -> bool {
        self.facts
            .iter()
            .any(|f| f.user_id == user_id && f.imported)
    }

    /// Todos los datos de una dimensión, con lo propio primero.
    fn all(&self, user_id: i64, dimension: &str) -> String {
        self.of(user_id, dimension)
            .map(|f| f.text.trim_end_matches('.'))
            .collect::<Vec<_>>()
            .join(". ")
    }

    fn of<'a>(&'a self, user_id: i64, dimension: &'a str) -> impl Iterator<Item = &'a Fact> {
        self.facts
            .iter()
            .filter(move |f| f.user_id == user_id && f.dimension == dimension)
    }

    fn first(&self, user_id: i64, dimension: &str) -> Option<String> {
        self.of(user_id, dimension).next().map(|f| f.text.clone())
    }

    fn species(&self, user_id: i64) -> Option<String> {
        let species = self.first(user_id, "especie")?;
        let mut out = format!("Fursona: {species}");
        if let Some(name) = self.first(user_id, "nombre_fursona") {
            out.push_str(&format!(", llamada {name}"));
        }
        Some(out)
    }

    /// Nombres de los miembros con los que más anda; primero los que aparecen en `text`.
    fn relations(&self, user_id: i64, text: &str) -> Vec<&Fact> {
        let asked = words(text);
        let mut list: Vec<&Fact> = self.of(user_id, "relacion").collect();
        let mentioned = |f: &&Fact| {
            words(&f.about)
                .iter()
                .any(|w| w.len() >= 4 && asked.contains(w))
        };
        if list.iter().any(mentioned) {
            list.retain(mentioned);
        }
        list
    }

    fn attended(&self, user_id: i64, kind: &str) -> String {
        join(
            self.events
                .iter()
                .filter(|e| {
                    e.kind == kind
                        && e.participants
                            .iter()
                            .any(|(id, s)| *id == user_id && PRESENT.contains(&s.as_str()))
                })
                .take(MAX_EVENTS)
                .map(|e| format!("{} ({})", e.title, e.date)),
        )
    }

    fn view(&self, user_id: i64, dimension: Dimension, text: &str) -> Option<String> {
        let labelled =
            |label: &str, body: String| (!body.is_empty()).then(|| format!("{label}: {body}"));
        match dimension {
            Dimension::Species => {
                let traits = join(self.of(user_id, "rasgo").map(|f| f.text.clone()));
                let mut out = self.species(user_id)?;
                if !traits.is_empty() {
                    out.push_str(&format!("; {traits}"));
                }
                Some(out)
            }
            Dimension::Personality => {
                let all = self.all(user_id, "personalidad");
                (!all.is_empty()).then_some(all)
            }
            Dimension::Relations => labelled(
                "Relaciones",
                self.relations(user_id, text)
                    .iter()
                    .take(4)
                    .map(|f| format!("con {}: {}", f.about, f.text))
                    .collect::<Vec<_>>()
                    .join(" / "),
            ),
            Dimension::Jokes => {
                let jokes = self.all(user_id, "chiste");
                let told = normalize(&jokes);
                let nicknames = join(
                    self.of(user_id, "apodo")
                        .map(|f| f.text.clone())
                        .filter(|n| !told.contains(&normalize(n))),
                );
                let mut out = labelled("Chistes del grupo (no son hechos)", jokes);
                if let Some(n) = labelled("Le dicen", nicknames) {
                    out = Some(match out {
                        Some(o) => format!("{o} {n}"),
                        None => n,
                    });
                }
                out
            }
            Dimension::Meets => {
                let mut list = vec![self.attended(user_id, "meet"), self.all(user_id, "meet")];
                list.retain(|x| !x.is_empty());
                labelled("Meets en las que estuvo", list.join(", "))
            }
            Dimension::Activities => {
                let mut list = vec![self.attended(user_id, "actividad")];
                list.extend(
                    self.of(user_id, "actividad")
                        .take(4)
                        .map(|f| f.text.clone()),
                );
                list.retain(|x| !x.is_empty());
                labelled("Actividades", list.join(", "))
            }
            Dimension::Tastes => labelled("Le gusta", self.all(user_id, "gusto")),
        }
    }

    fn summary(&self, user_id: i64) -> Vec<String> {
        let mut parts = Vec::new();
        parts.extend(self.species(user_id));
        parts.extend(self.view(user_id, Dimension::Personality, ""));
        parts.extend(self.view(user_id, Dimension::Jokes, ""));
        parts.extend(self.view(user_id, Dimension::Tastes, ""));
        let close = join(
            self.relations(user_id, "")
                .iter()
                .take(3)
                .map(|f| f.about.clone()),
        );
        if !close.is_empty() {
            parts.push(format!("Anda sobre todo con: {close}"));
        }
        let recent = self
            .memories
            .iter()
            .filter(|(id, _)| *id == user_id)
            .take(3)
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        if !recent.is_empty() {
            // Van primero para que el recorte no se las lleve.
            let recent: String = recent.chars().take(200).collect();
            parts.insert(parts.len().min(1), format!("Recuerdos: {recent}"));
        }
        parts
    }

    /// Lo que viene al caso de una persona: las dimensiones preguntadas o, si no se pregunta por
    /// ninguna (o no hay datos de esa), el resumen.
    pub fn describe(&self, user_id: i64, text: &str) -> Vec<String> {
        let parts: Vec<String> = asked(text)
            .into_iter()
            .filter_map(|d| self.view(user_id, d, text))
            .collect();
        if parts.is_empty() {
            self.summary(user_id)
        } else {
            parts
        }
    }

    /// Lo que no cuadra de su perfil, para que Mailo lo pueda aclarar con la propia persona.
    pub fn doubt(&self, user_id: i64) -> Option<String> {
        self.first(user_id, "contradiccion")
    }

    /// Para un comentario que no nombra a nadie: de quién es la palabra poco común que se usó.
    /// Devuelve (miembro, palabra, dimensión, dato).
    pub fn related(&self, text: &str) -> Vec<(i64, String, String, String)> {
        let mut out: Vec<(i64, String, String, String)> = Vec::new();
        let facts: Vec<(&Fact, HashSet<String>)> = self
            .facts
            .iter()
            .filter(|f| SEARCHABLE.contains(&f.dimension.as_str()))
            .map(|f| (f, words(&f.text)))
            .collect();
        for word in normalize(text).split(' ') {
            let stem = word.strip_suffix('s').unwrap_or(word);
            if stem.len() < 4 || STOPWORDS.contains(&word) || STOPWORDS.contains(&stem) {
                continue;
            }
            let mut matches: Vec<&Fact> = facts
                .iter()
                .filter(|(_, w)| w.contains(stem))
                .map(|(f, _)| *f)
                .collect();
            let owners: HashSet<i64> = matches.iter().map(|f| f.user_id).collect();
            if owners.len() > MAX_OWNERS {
                continue;
            }
            matches.sort_by_key(|f| SEARCHABLE.iter().position(|d| *d == f.dimension));
            for f in matches {
                if out.len() < MAX_RELATED && !out.iter().any(|(id, ..)| *id == f.user_id) {
                    out.push((
                        f.user_id,
                        word.to_string(),
                        f.dimension.clone(),
                        f.text.clone(),
                    ));
                }
            }
        }
        out
    }

    /// "¿Quiénes fueron a la cena?": el evento más reciente cuyo título se nombra y sus asistentes.
    pub fn event_in(&self, text: &str) -> Option<(&Event, Vec<i64>)> {
        let dimensions = asked(text);
        let about_events = normalize(text).starts_with("quien")
            || normalize(text).contains(" quien")
            || dimensions.contains(&Dimension::Meets)
            || dimensions.contains(&Dimension::Activities);
        if !about_events {
            return None;
        }
        let said = words(text);
        let generic = words("meet meets dinamica encuesta para grupo quien fueron");
        self.events
            .iter()
            .map(|e| {
                let hits = words(&e.title)
                    .iter()
                    .filter(|w| w.len() >= 4 && !generic.contains(*w) && said.contains(*w))
                    .count();
                (hits, e)
            })
            .filter(|(hits, _)| *hits > 0)
            // Más coincidencias y, a igualdad, el más reciente (vienen en ese orden).
            .rev()
            .max_by_key(|(hits, _)| *hits)
            .map(|(_, e)| {
                let present = e
                    .participants
                    .iter()
                    .filter(|(_, s)| PRESENT.contains(&s.as_str()))
                    .map(|(id, _)| *id)
                    .collect();
                (e, present)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(user_id: i64, dimension: &str, text: &str, about: &str) -> Fact {
        Fact {
            user_id,
            dimension: dimension.into(),
            text: text.into(),
            about: about.into(),
            imported: true,
        }
    }

    fn knowledge() -> Knowledge {
        let event = |title: &str, date: &str| Event {
            kind: "meet".into(),
            title: title.into(),
            date: date.into(),
            participants: vec![(1, "asistió".into()), (2, "no fue".into())],
        };
        Knowledge {
            memories: Vec::new(),
            facts: vec![
                fact(1, "especie", "lince", ""),
                fact(1, "apodo", "calcetines", ""),
                fact(1, "gusto", "el ajedrez", ""),
                fact(2, "gusto", "la pizza", ""),
                fact(2, "relacion", "discuten de futbol", "Tuno"),
                fact(3, "gusto", "la pizza", ""),
                fact(4, "gusto", "la pizza", ""),
            ],
            events: vec![
                event("Cena de fin de año", "2026-12-13"),
                event("Cena de bienvenida", "2026-01-10"),
            ],
        }
    }

    #[test]
    fn responde_solo_la_dimension_preguntada() {
        let k = knowledge();
        assert_eq!(
            k.describe(1, "que le gusta a Rin?"),
            ["Le gusta: el ajedrez"]
        );
        assert_eq!(
            k.describe(1, "quien es Rin?"),
            [
                "Fursona: lince",
                "Le dicen: calcetines",
                "Le gusta: el ajedrez"
            ]
        );
        assert_eq!(
            k.describe(1, "en que meets estuvo"),
            ["Meets en las que estuvo: Cena de fin de año (2026-12-13), \
              Cena de bienvenida (2026-01-10)"]
        );
    }

    #[test]
    fn un_comentario_suelto_encuentra_a_su_dueno_solo_si_la_palabra_es_rara() {
        let k = knowledge();
        let found = k.related("es adicto a los calcetines");
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].0, found[0].2.as_str()), (1, "apodo"));
        // La pizza le gusta a tres: no identifica a nadie.
        assert!(k.related("quiero pizza").is_empty());
    }

    #[test]
    fn dice_quien_fue_al_evento_nombrado() {
        let k = knowledge();
        let (event, present) = k
            .event_in("quienes fueron a la cena de fin de año?")
            .unwrap();
        assert_eq!((event.date.as_str(), present), ("2026-12-13", vec![1]));
        assert_eq!(
            k.event_in("quien quiere cena").unwrap().0.date,
            "2026-12-13"
        );
        assert!(k.event_in("que rica la cena").is_none());
    }
}
