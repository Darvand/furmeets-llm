//! Lo que Mailo aprende cuando le hablan. El LLM solo propone los datos; aquí se decide qué entra.
//!
//! Lo que alguien dice de sí mismo se aplica de una vez. Lo que dicen otros queda de candidato hasta
//! que lo repitan suficientes personas en días distintos. Los chistes y apodos los arman los demás.

use anyhow::Context;
use serde::Deserialize;
use sqlx::SqlitePool;

use super::{
    extract::{is_off_limits_joke, is_sensitive},
    recall::normalize,
};

/// Lo que dicen otros necesita tantas personas distintas, en tantos días distintos.
const MIN_REPORTERS: i64 = 3;
const MIN_DAYS: i64 = 2;
const MAX_CLAIMS: usize = 3;
const MAX_TEXT_CHARS: usize = 120;
/// Datos que una persona puede aportar al día, y entre todos.
const MAX_PER_AUTHOR_DAY: i64 = 15;
const MAX_PER_DAY: i64 = 150;
/// Al pasar de aquí los recuerdos de alguien se resumen.
pub const MAX_LOG_CHARS: i64 = 600;
const MAX_SUMMARY_CHARS: usize = 300;
/// Datos existentes que se le muestran al LLM por persona.
const MAX_KNOWN: i64 = 25;

const DIMENSIONS: &[&str] = &[
    "especie",
    "nombre_fursona",
    "rasgo",
    "personalidad",
    "relacion",
    "gusto",
    "actividad",
    "meet",
    "chiste",
    "apodo",
];
/// Solo tienen un valor: uno nuevo reemplaza al anterior.
const SINGLE: &[&str] = &["especie", "nombre_fursona"];

fn is_joke(dimension: &str) -> bool {
    dimension == "chiste" || dimension == "apodo"
}

/// Solo se consulta al LLM si el mensaje habla de quien lo escribe o de otro miembro.
pub fn worth_learning(text: &str, mentions_someone: bool) -> bool {
    let n = format!(" {} ", normalize(text));
    let first_person = [
        " yo ",
        " me ",
        " mi ",
        " mis ",
        " soy ",
        " estoy ",
        " fui ",
        " voy ",
        " tengo ",
        " odio ",
        " amo ",
        " prefiero ",
        " juego ",
    ]
    .iter()
    .any(|w| n.contains(w));
    n.split_whitespace().count() >= 3 && (first_person || mentions_someone)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Claim {
    /// "yo" o el nombre del miembro.
    pub sobre: String,
    pub dimension: String,
    pub texto: String,
    /// "agrega", "niega" o "corrige".
    pub accion: String,
    /// Número del dato ya conocido al que se refiere.
    #[serde(deserialize_with = "fact_number")]
    pub existente: Option<i64>,
    /// En una relación, con quién.
    pub con: Option<String>,
}

fn fact_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(value
        .as_i64()
        .or_else(|| value.as_str()?.trim_start_matches('#').parse().ok()))
}

pub fn parse_claims(reply: &str) -> Vec<Claim> {
    #[derive(Deserialize)]
    struct Out {
        datos: Vec<Claim>,
    }
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        return Vec::new();
    };
    reply
        .get(start..=end)
        .and_then(|json| serde_json::from_str::<Out>(json).ok())
        .map(|o| o.datos.into_iter().take(MAX_CLAIMS).collect())
        .unwrap_or_default()
}

/// Los datos que ya se tienen de alguien, numerados, para que el LLM reconozca repeticiones.
pub async fn known_facts(pool: &SqlitePool, user_id: i64) -> anyhow::Result<String> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, dimension, text FROM member_facts
         WHERE user_id = ? AND dimension NOT IN ('relacion', 'contradiccion', 'actividad')
         ORDER BY updated_at DESC, id DESC LIMIT ?",
    )
    .bind(user_id)
    .bind(MAX_KNOWN)
    .fetch_all(pool)
    .await
    .context("Error consultando los datos conocidos")?;
    Ok(rows
        .into_iter()
        .map(|(id, dimension, text)| {
            let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
            format!("#{id} [{dimension}] {text}\n")
        })
        .collect())
}

/// El texto que se va a guardar, o `None` si no se puede guardar.
fn acceptable(dimension: &str, text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // A Mailo se le llama al hablarle: eso no es el nombre ni el apodo de nadie.
    let bot_name = matches!(dimension, "nombre_fursona" | "apodo") && normalize(&text) == "mailo";
    let blocked = text.is_empty()
        || bot_name
        || text.chars().count() > MAX_TEXT_CHARS
        || text.contains('@')
        || text.contains("http")
        || if is_joke(dimension) {
            is_off_limits_joke(&text)
        } else {
            is_sensitive(&text)
        };
    (!blocked).then_some(text)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Cambió el perfil.
    Applied,
    /// Quedó anotado hasta que lo repitan.
    Pending,
    Ignored,
}

struct Existing {
    id: i64,
    status: String,
}

async fn find_existing(
    pool: &SqlitePool,
    user_id: i64,
    claim: &Claim,
    text: &str,
) -> anyhow::Result<Option<Existing>> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, text, status FROM member_facts WHERE user_id = ? AND dimension = ?",
    )
    .bind(user_id)
    .bind(&claim.dimension)
    .fetch_all(pool)
    .await
    .context("Error buscando el dato")?;
    let wanted = normalize(text);
    Ok(rows
        .into_iter()
        // El número que da el LLM solo vale si es de esa persona y esa dimensión.
        .find(|(id, t, _)| claim.existente == Some(*id) || normalize(t) == wanted)
        .map(|(id, _, status)| Existing { id, status }))
}

async fn set_fact(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    source: &str,
    now_ts: i64,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE member_facts SET status = ?, source = ?, updated_at = ? WHERE id = ?")
        .bind(status)
        .bind(source)
        .bind(now_ts)
        .bind(id)
        .execute(pool)
        .await
        .context("Error actualizando el dato")?;
    Ok(())
}

async fn insert_fact(
    pool: &SqlitePool,
    user_id: i64,
    claim: &Claim,
    text: &str,
    source: &str,
    status: &str,
    now_ts: i64,
) -> anyhow::Result<i64> {
    Ok(sqlx::query(
        "INSERT INTO member_facts
            (user_id, dimension, text, about, source, status, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(&claim.dimension)
    .bind(text)
    .bind(claim.con.as_deref().unwrap_or_default())
    .bind(source)
    .bind(status)
    .bind(now_ts)
    .bind(now_ts)
    .execute(pool)
    .await
    .context("Error guardando el dato")?
    .last_insert_rowid())
}

/// En las dimensiones de un solo valor, el nuevo deja atrás a los demás.
async fn replace_others(
    pool: &SqlitePool,
    user_id: i64,
    dimension: &str,
    keep: i64,
    source: &str,
    now_ts: i64,
) -> anyhow::Result<()> {
    if SINGLE.contains(&dimension) {
        sqlx::query(
            "UPDATE member_facts SET status = 'replaced', source = ?, updated_at = ?
             WHERE user_id = ? AND dimension = ? AND id != ? AND status = 'active'",
        )
        .bind(source)
        .bind(now_ts)
        .bind(user_id)
        .bind(dimension)
        .bind(keep)
        .execute(pool)
        .await
        .context("Error reemplazando el dato anterior")?;
    }
    Ok(())
}

async fn log_change(
    pool: &SqlitePool,
    user_id: i64,
    text: &str,
    now_ts: i64,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO profile_log (user_id, text, created_at) VALUES (?, ?, ?)")
        .bind(user_id)
        .bind(text)
        .bind(now_ts)
        .execute(pool)
        .await
        .context("Error anotando el recuerdo")?;
    Ok(())
}

async fn report(pool: &SqlitePool, fact_id: i64, author: i64, day: &str) -> anyhow::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO fact_reports (fact_id, reporter_id, day) VALUES (?, ?, ?)")
        .bind(fact_id)
        .bind(author)
        .bind(day)
        .execute(pool)
        .await
        .context("Error anotando quién lo dijo")?;
    Ok(())
}

async fn over_limit(pool: &SqlitePool, author: i64, day: &str) -> anyhow::Result<bool> {
    let (mine, all): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(reporter_id = ?), 0), COUNT(*) FROM fact_reports WHERE day = ?",
    )
    .bind(author)
    .bind(day)
    .fetch_one(pool)
    .await
    .context("Error contando lo aprendido hoy")?;
    Ok(mine >= MAX_PER_AUTHOR_DAY || all >= MAX_PER_DAY)
}

/// Aplica un dato que `author` dijo sobre `subject`. `day` es la fecha local (AAAA-MM-DD).
pub async fn apply(
    pool: &SqlitePool,
    author: i64,
    subject: i64,
    claim: &Claim,
    day: &str,
    now_ts: i64,
) -> anyhow::Result<Outcome> {
    let dimension = claim.dimension.as_str();
    let own = author == subject;
    if !DIMENSIONS.contains(&dimension)
        || (own && is_joke(dimension))
        || over_limit(pool, author, day).await?
    {
        return Ok(Outcome::Ignored);
    }
    let Some(text) = acceptable(dimension, &claim.texto) else {
        return Ok(Outcome::Ignored);
    };
    let existing = find_existing(pool, subject, claim, &text).await?;

    if own {
        return apply_own(pool, subject, claim, &text, existing, day, now_ts).await;
    }

    // Desmentir es cosa de la propia persona, y lo que ella negó no vuelve.
    if claim.accion == "niega" {
        return Ok(Outcome::Ignored);
    }
    let id = match existing {
        Some(e) if e.status == "candidate" => e.id,
        Some(_) => return Ok(Outcome::Ignored),
        None => insert_fact(pool, subject, claim, &text, "others", "candidate", now_ts).await?,
    };
    report(pool, id, author, day).await?;
    let (reporters, days): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(DISTINCT reporter_id), COUNT(DISTINCT day) FROM fact_reports
         WHERE fact_id = ? AND reporter_id != ?",
    )
    .bind(id)
    .bind(subject)
    .fetch_one(pool)
    .await
    .context("Error contando quiénes lo dicen")?;
    if reporters < MIN_REPORTERS || days < MIN_DAYS {
        return Ok(Outcome::Pending);
    }
    // Lo que la persona dijo de sí misma no lo cambia el grupo.
    let said_by_self: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM member_facts
         WHERE user_id = ? AND dimension = ? AND source = 'self' AND status = 'active'",
    )
    .bind(subject)
    .bind(dimension)
    .fetch_one(pool)
    .await
    .context("Error consultando lo propio")?;
    if SINGLE.contains(&dimension) && said_by_self > 0 {
        return Ok(Outcome::Pending);
    }
    set_fact(pool, id, "active", "others", now_ts).await?;
    replace_others(pool, subject, dimension, id, "others", now_ts).await?;
    let entry = format!("{day}: el grupo dice ({dimension}) {text}");
    log_change(pool, subject, &entry, now_ts).await?;
    Ok(Outcome::Applied)
}

async fn apply_own(
    pool: &SqlitePool,
    subject: i64,
    claim: &Claim,
    text: &str,
    existing: Option<Existing>,
    day: &str,
    now_ts: i64,
) -> anyhow::Result<Outcome> {
    let dimension = claim.dimension.as_str();
    let (id, entry) = match (claim.accion.as_str(), existing) {
        ("niega", Some(e)) => {
            set_fact(pool, e.id, "denied", "self", now_ts).await?;
            (e.id, format!("{day}: dijo que ya no ({dimension}) {text}"))
        }
        ("niega", None) => return Ok(Outcome::Ignored),
        (action, existing) => {
            // Corregir es negar el anterior y guardar el nuevo.
            if let (true, Some(e)) = (action == "corrige", &existing) {
                set_fact(pool, e.id, "denied", "self", now_ts).await?;
            }
            let id = match existing {
                Some(e) if action != "corrige" => {
                    set_fact(pool, e.id, "active", "self", now_ts).await?;
                    // Confirmar algo que ya estaba no es un cambio.
                    if e.status == "active" {
                        report(pool, e.id, subject, day).await?;
                        return Ok(Outcome::Ignored);
                    }
                    e.id
                }
                _ => insert_fact(pool, subject, claim, text, "self", "active", now_ts).await?,
            };
            replace_others(pool, subject, dimension, id, "self", now_ts).await?;
            (id, format!("{day}: contó ({dimension}) {text}"))
        }
    };
    report(pool, id, subject, day).await?;
    log_change(pool, subject, &entry, now_ts).await?;
    Ok(Outcome::Applied)
}

/// Si la persona dice que fue (o no) a un evento ya conocido, se corrige su participación.
pub async fn set_attendance(
    pool: &SqlitePool,
    user_id: i64,
    title: &str,
    date: &str,
    attended: bool,
    day: &str,
    now_ts: i64,
) -> anyhow::Result<Outcome> {
    let status = if attended { "asistió" } else { "no fue" };
    let changed = sqlx::query(
        "INSERT INTO event_participation (event_id, user_id, status, source)
         SELECT id, ?, ?, 'self' FROM group_events WHERE title = ? AND date = ?
         ON CONFLICT (event_id, user_id)
         DO UPDATE SET status = excluded.status, source = 'self'",
    )
    .bind(user_id)
    .bind(status)
    .bind(title)
    .bind(date)
    .execute(pool)
    .await
    .context("Error guardando la asistencia")?
    .rows_affected();
    if changed == 0 {
        return Ok(Outcome::Ignored);
    }
    let entry = format!("{day}: dijo que {status} a {title} ({date})");
    log_change(pool, user_id, &entry, now_ts).await?;
    Ok(Outcome::Applied)
}

/// Los recuerdos de alguien si ya pasaron del tope y toca resumirlos.
pub async fn memories_to_compact(
    pool: &SqlitePool,
    user_id: i64,
) -> anyhow::Result<Option<String>> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT text FROM profile_log WHERE user_id = ? ORDER BY id")
            .bind(user_id)
            .fetch_all(pool)
            .await
            .context("Error consultando los recuerdos")?;
    let size: usize = rows.iter().map(|t| t.chars().count()).sum();
    Ok((rows.len() > 1 && size as i64 > MAX_LOG_CHARS).then(|| rows.join("\n")))
}

/// Cambia todos los recuerdos de alguien por su resumen.
pub async fn save_summary(
    pool: &SqlitePool,
    user_id: i64,
    summary: &str,
    now_ts: i64,
) -> anyhow::Result<()> {
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary: String = summary.chars().take(MAX_SUMMARY_CHARS).collect();
    if summary.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await.context("Error iniciando transacción")?;
    sqlx::query("DELETE FROM profile_log WHERE user_id = ?")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO profile_log (user_id, text, created_at) VALUES (?, ?, ?)")
        .bind(user_id)
        .bind(&summary)
        .bind(now_ts)
        .execute(&mut *tx)
        .await?;
    tx.commit().await.context("Error guardando el resumen")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::db::init_pool("sqlite::memory:").await.unwrap()
    }

    fn claim(dimension: &str, text: &str, action: &str) -> Claim {
        Claim {
            dimension: dimension.into(),
            texto: text.into(),
            accion: action.into(),
            ..Claim::default()
        }
    }

    #[test]
    fn the_bot_name_is_never_learned_as_a_name() {
        assert_eq!(acceptable("nombre_fursona", "Mailo"), None);
        assert_eq!(acceptable("apodo", "mailo"), None);
        assert!(acceptable("nombre_fursona", "Rin").is_some());
    }

    async fn active(pool: &SqlitePool, dimension: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT text FROM member_facts
             WHERE user_id = 1 AND dimension = ? AND status = 'active' ORDER BY id",
        )
        .bind(dimension)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn lo_de_otros_necesita_tres_personas_en_dos_dias() {
        let pool = pool().await;
        let c = claim("gusto", "el queso", "agrega");
        // Tres personas el mismo día, o la misma persona varios días, no bastan.
        for (author, day) in [(2, "d1"), (3, "d1"), (4, "d1"), (2, "d2")] {
            assert_eq!(
                apply(&pool, author, 1, &c, day, 1).await.unwrap(),
                if day == "d2" {
                    Outcome::Applied
                } else {
                    Outcome::Pending
                }
            );
        }
        assert_eq!(active(&pool, "gusto").await, ["el queso"]);
    }

    #[tokio::test]
    async fn lo_propio_entra_de_una_vez_y_manda_sobre_los_demas() {
        let pool = pool().await;
        let own = |d: &str, t: &str, a: &str| claim(d, t, a);
        let lynx = own("especie", "lince", "agrega");
        assert_eq!(
            apply(&pool, 1, 1, &lynx, "d1", 1).await.unwrap(),
            Outcome::Applied
        );
        let fox = own("especie", "zorro", "agrega");
        for (author, day) in [(2, "d1"), (3, "d2"), (4, "d3")] {
            assert_eq!(
                apply(&pool, author, 1, &fox, day, 2).await.unwrap(),
                Outcome::Pending
            );
        }
        assert_eq!(active(&pool, "especie").await, ["lince"]);

        // Lo que la persona niega no vuelve aunque lo repitan.
        let cheese = own("gusto", "el queso", "agrega");
        apply(&pool, 1, 1, &cheese, "d1", 3).await.unwrap();
        let no = own("gusto", "el queso", "niega");
        apply(&pool, 1, 1, &no, "d2", 4).await.unwrap();
        assert!(active(&pool, "gusto").await.is_empty());
        assert_eq!(
            apply(&pool, 2, 1, &cheese, "d3", 5).await.unwrap(),
            Outcome::Ignored
        );
    }

    #[tokio::test]
    async fn los_chistes_no_se_los_pone_uno_mismo_ni_entra_lo_sensible() {
        let pool = pool().await;
        let nickname = claim("apodo", "calcetines", "agrega");
        assert_eq!(
            apply(&pool, 1, 1, &nickname, "d1", 1).await.unwrap(),
            Outcome::Ignored
        );
        for bad in [
            claim("gusto", "tiene VIH", "agrega"),
            claim("gusto", "mira http://x.co", "agrega"),
            claim("otra", "algo", "agrega"),
        ] {
            assert_eq!(
                apply(&pool, 1, 1, &bad, "d1", 1).await.unwrap(),
                Outcome::Ignored
            );
        }
    }

    #[tokio::test]
    async fn los_recuerdos_se_compactan_al_pasar_el_tope() {
        let pool = pool().await;
        for i in 0..12 {
            log_change(&pool, 1, &"x".repeat(60), i).await.unwrap();
        }
        assert!(memories_to_compact(&pool, 1).await.unwrap().is_some());
        save_summary(&pool, 1, "resumen", 20).await.unwrap();
        assert!(memories_to_compact(&pool, 1).await.unwrap().is_none());
        let left: Vec<String> = sqlx::query_scalar("SELECT text FROM profile_log")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, ["resumen"]);
    }

    #[test]
    fn solo_consulta_al_modelo_si_hablan_de_alguien() {
        assert!(worth_learning("mailo yo soy un lince", false));
        assert!(worth_learning("mailo Rin adora el queso", true));
        assert!(!worth_learning("mailo que hora es", false));
        let claims = parse_claims("ok {\"datos\":[{\"sobre\":\"yo\",\"dimension\":\"gusto\"}]}");
        assert_eq!(claims.len(), 1);
        assert!(parse_claims("nada").is_empty());
        let numbered = parse_claims("{\"datos\":[{\"existente\":\"#7\"}]}");
        assert_eq!(numbered[0].existente, Some(7));
    }
}
