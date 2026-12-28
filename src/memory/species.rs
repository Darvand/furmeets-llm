//! Búsqueda determinista de especies en el historial: qué dice una persona de sí misma y qué le
//! dicen los demás. El modelo decide después, pero solo sobre estas pruebas.

/// (especie, formas en que aparece en el chat). Sin tildes; los plurales se detectan solos.
/// "zorra" y "perra" se omiten a propósito: casi siempre son insultos en broma.
const SPECIES: &[(&str, &[&str])] = &[
    (
        "lobo",
        &[
            "lobo", "loba", "lobito", "lobita", "lobazo", "wolf", "woof", "lobezno",
        ],
    ),
    (
        "zorro",
        &["zorro", "zorrito", "zorrita", "fox", "foxito", "foxy"],
    ),
    ("fennec", &["fennec", "fenec", "feneco"]),
    ("kitsune", &["kitsune"]),
    (
        "perro",
        &[
            "perro", "perrito", "perrita", "perrito", "dog", "doggo", "puppy", "cachorro",
        ],
    ),
    ("husky", &["husky", "huski"]),
    ("pastor alemán", &["pastor aleman"]),
    ("coyote", &["coyote"]),
    ("chacal", &["chacal"]),
    ("hiena", &["hiena", "hienita", "hyena"]),
    (
        "gato",
        &["gato", "gata", "gatito", "gatita", "cat", "michi", "minino"],
    ),
    ("león", &["leon", "leona", "leoncito", "lion"]),
    ("tigre", &["tigre", "tigresa", "tigrito", "tiger"]),
    (
        "leopardo de las nieves",
        &["leopardo de las nieves", "snow leopard", "irbis"],
    ),
    ("leopardo", &["leopardo"]),
    ("pantera", &["pantera"]),
    ("jaguar", &["jaguar"]),
    ("puma", &["puma"]),
    ("lince", &["lince"]),
    ("ocelote", &["ocelote"]),
    (
        "dragón",
        &["dragon", "dragona", "dragoncito", "drake", "wyvern"],
    ),
    ("protogen", &["protogen", "proto", "protito"]),
    ("primagen", &["primagen"]),
    ("sergal", &["sergal"]),
    ("avali", &["avali"]),
    (
        "conejo",
        &[
            "conejo", "coneja", "conejito", "conejita", "bunny", "liebre",
        ],
    ),
    ("oso", &["oso", "osito", "osita", "bear"]),
    ("panda rojo", &["panda rojo", "red panda"]),
    ("panda", &["panda", "pandita"]),
    ("mapache", &["mapache", "mapachito", "raccoon"]),
    ("tejón", &["tejon", "tejoncito"]),
    ("nutria", &["nutria", "nutrita", "otter"]),
    ("hurón", &["huron", "huroncito", "ferret"]),
    ("zarigüeya", &["zarigueya", "zarigüeya", "chucha"]),
    ("venado", &["venado", "venadito", "ciervo", "deer"]),
    ("caballo", &["caballo", "yegua", "potro", "horse"]),
    ("unicornio", &["unicornio"]),
    ("vaca", &["vaca", "vaquita", "toro", "torito"]),
    ("cabra", &["cabra", "cabrita"]),
    ("oveja", &["oveja", "ovejita", "borrego"]),
    ("ratón", &["raton", "ratoncito", "rata", "ratita"]),
    ("ardilla", &["ardilla"]),
    ("hámster", &["hamster"]),
    ("erizo", &["erizo"]),
    ("capibara", &["capibara", "chiguiro"]),
    ("koala", &["koala"]),
    ("canguro", &["canguro"]),
    ("mono", &["mico", "simio"]),
    ("murciélago", &["murcielago", "murci", "bat"]),
    (
        "cuervo",
        &[
            "cuervo", "cuervito", "corvus", "corvido", "graja", "grajo", "crow", "raven",
        ],
    ),
    ("águila", &["aguila", "halcon"]),
    ("búho", &["buho", "lechuza"]),
    ("loro", &["loro", "guacamaya"]),
    ("pato", &["pato", "patito"]),
    ("ave", &["ave", "pajaro", "pajarito", "birb"]),
    ("tiburón", &["tiburon", "tiburoncito", "shark"]),
    ("orca", &["orca"]),
    ("delfín", &["delfin"]),
    ("ajolote", &["ajolote", "axolotl"]),
    ("rana", &["rana", "ranita", "sapo"]),
    ("lagarto", &["lagarto", "lagartija", "gecko"]),
    ("serpiente", &["serpiente", "culebra", "snake"]),
    ("cocodrilo", &["cocodrilo", "caiman"]),
    ("dinosaurio", &["dinosaurio", "dino", "raptor"]),
    ("grifo", &["grifo"]),
    ("quimera", &["quimera"]),
];

/// Especies que son un caso de otra: decir "soy un ave" también apoya a "cuervo".
const PARENTS: &[(&str, &str)] = &[
    ("cuervo", "ave"),
    ("águila", "ave"),
    ("búho", "ave"),
    ("loro", "ave"),
    ("pato", "ave"),
    ("husky", "perro"),
    ("pastor alemán", "perro"),
    ("fennec", "zorro"),
    ("leopardo de las nieves", "leopardo"),
];

pub fn parent(species: &str) -> Option<&'static str> {
    PARENTS
        .iter()
        .find(|(child, _)| *child == species)
        .map(|(_, parent)| *parent)
}

const EMOJIS: &[(char, &str)] = &[
    ('🐺', "lobo"),
    ('🦊', "zorro"),
    ('🐶', "perro"),
    ('🐕', "perro"),
    ('🐱', "gato"),
    ('🐈', "gato"),
    ('🦁', "león"),
    ('🐯', "tigre"),
    ('🐅', "tigre"),
    ('🐆', "leopardo"),
    ('🐉', "dragón"),
    ('🐲', "dragón"),
    ('🐰', "conejo"),
    ('🐇', "conejo"),
    ('🐻', "oso"),
    ('🐼', "panda"),
    ('🦝', "mapache"),
    ('🦡', "tejón"),
    ('🦦', "nutria"),
    ('🦌', "venado"),
    ('🐴', "caballo"),
    ('🦄', "unicornio"),
    ('🐮', "vaca"),
    ('🐐', "cabra"),
    ('🐑', "oveja"),
    ('🐭', "ratón"),
    ('🐿', "ardilla"),
    ('🦇', "murciélago"),
    ('🦅', "águila"),
    ('🦉', "búho"),
    ('🦜', "loro"),
    ('🦆', "pato"),
    ('🐦', "ave"),
    ('🦈', "tiburón"),
    ('🐬', "delfín"),
    ('🐸', "rana"),
    ('🦎', "lagarto"),
    ('🐍', "serpiente"),
    ('🐊', "cocodrilo"),
    ('🦖', "dinosaurio"),
];

/// Palabras que indican que se habla de una fursona aunque no se nombre una especie conocida.
const FURSONA_WORDS: [&str; 7] = [
    "fursona",
    "fursuit",
    "especie",
    "hibrido",
    "refsheet",
    "ref sheet",
    "mi oc",
];

/// Minúsculas, sin tildes y con un solo espacio entre palabras (la puntuación se descarta).
/// Empieza y termina en espacio para buscar palabras completas con `contains`.
pub fn normalize(text: &str) -> String {
    let mut out = String::from(" ");
    for c in text.chars().flat_map(char::to_lowercase) {
        let c = match c {
            'á' | 'à' | 'ä' => 'a',
            'é' | 'è' | 'ë' => 'e',
            'í' | 'ì' | 'ï' => 'i',
            'ó' | 'ò' | 'ö' => 'o',
            'ú' | 'ù' | 'ü' => 'u',
            other => other,
        };
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    if !out.ends_with(' ') {
        out.push(' ');
    }
    out
}

fn has_word(normalized: &str, word: &str) -> bool {
    ["", "s", "es"]
        .iter()
        .any(|plural| normalized.contains(&format!(" {word}{plural} ")))
}

/// Especies nombradas en un texto.
pub fn species_in(text: &str) -> Vec<&'static str> {
    // "qué oso" es vergüenza ajena, no un animal.
    let n = normalize(text).replace(" que oso ", " ");
    let mut found: Vec<&'static str> = SPECIES
        .iter()
        .filter(|(_, words)| words.iter().any(|w| has_word(&n, w)))
        .map(|(species, _)| *species)
        .collect();
    // "panda rojo" no es además un panda.
    for (specific, generic) in [
        ("panda rojo", "panda"),
        ("leopardo de las nieves", "leopardo"),
    ] {
        if found.contains(&specific) {
            found.retain(|s| *s != generic);
        }
    }
    found
}

/// Especies sugeridas por los emojis o palabras de un nombre de Telegram.
pub fn species_in_name(name: &str) -> Vec<&'static str> {
    let mut found = species_in(name);
    for (emoji, species) in EMOJIS {
        if name.contains(*emoji) && !found.contains(species) {
            found.push(species);
        }
    }
    found
}

pub fn mentions_fursona(text: &str) -> bool {
    let n = normalize(text);
    FURSONA_WORDS.iter().any(|w| has_word(&n, w))
}

/// ¿La persona habla de sí misma? ("soy un lobo", "mi fursona es...", "mi cola de zorro").
pub fn is_self_declaration(text: &str) -> bool {
    let n = normalize(text);
    let possessive = [
        " mi fursona ",
        " mi fursuit ",
        " mi oc ",
        " mi personaje ",
        " mi especie ",
        " mi ref ",
        " mi cola ",
        " mis orejas ",
        " mis patitas ",
        " me identifico ",
        " yo como ",
    ];
    if possessive.iter().any(|p| n.contains(p))
        && (!species_in(text).is_empty() || n.contains(" es ") || n.contains(" soy "))
    {
        return true;
    }
    // "soy" seguido de una especie a pocas palabras.
    let words: Vec<&str> = n.split_whitespace().collect();
    words.iter().enumerate().any(|(i, w)| {
        let negated = i > 0 && words[i - 1] == "no";
        *w == "soy" && !negated && {
            let after = words[i + 1..words.len().min(i + 5)].join(" ");
            !species_in(&after).is_empty()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_especies_con_diminutivos_tildes_y_plurales() {
        assert_eq!(species_in("Los LOBITOS, jaja"), vec!["lobo"]);
        assert_eq!(species_in("un dragón!"), vec!["dragón"]);
        assert_eq!(species_in("soy un panda rojo"), vec!["panda rojo"]);
        assert!(species_in("uy que oso").is_empty());
        assert!(species_in("el globo y el gatillo").is_empty());
        assert_eq!(species_in_name("Kiro 🦊"), vec!["zorro"]);
    }

    #[test]
    fn distingue_especie_y_subespecie() {
        assert_eq!(species_in("corvus frugilegus"), vec!["cuervo"]);
        assert_eq!(parent("cuervo"), Some("ave"));
        assert_eq!(parent("ave"), None);
    }

    #[test]
    fn distingue_una_declaracion_propia() {
        assert!(is_self_declaration("yo soy un lobo gris"));
        assert!(is_self_declaration("mi fursona es un bicho raro"));
        assert!(!is_self_declaration("no soy un perro"));
        assert!(!is_self_declaration("ese lobo está muy lindo"));
        assert!(!is_self_declaration("soy de Bello y tengo gripa"));
    }
}
