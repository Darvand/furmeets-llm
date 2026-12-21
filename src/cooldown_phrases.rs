//! Frases que Mailo responde cuando está en enfriamiento (rate limit),
//! para que no suene siempre igual.

use rand::Rng;

const PHRASES: &[&str] = &[
    "bro calma que me tienen corriendo mucho, dame unos segundos",
    "ey ey, uno a la vez que no soy pulpo",
    "espérame tantito que estoy recuperando el aliento",
    "uff, me tienen a mil. Dame un momentico",
    "pará pará, que me van a quemar los circuitos",
    "dame un respiro, que ando con la lengua afuera",
    "tranqui, ya casi. Estoy echándome un traguito de agua",
    "una cosa a la vez, mi gente, que no tengo 8 patas",
    "ahorita te atiendo, dejame coger aire",
    "calmaos, que me tienen más ocupado que cura en carnaval",
    "momentico, estoy en pausa técnica",
    "bro, me dejaron sin aliento. Dame unos segunditos",
    "ya voy, ya voy... no me corran tanto",
    "estoy en mi descanso de cinco segundos, no me jodan",
    "ey, que no soy máquina... bueno sí, pero igual necesito un break",
    "esperen que se me enfría el café",
    "vamos con calma, que esto no es una carrera",
    "uy no, me tienen loco. Dame un ratico",
    "dame un segundito que me estoy reiniciando mentalmente",
    "pasito a pasito, que me enredo",
    "espérame, que estoy contando hasta diez",
    "no me escriban todos a la vez que me mareo",
    "ando en modo ahorro de energía, dame un momento",
    "hermano, deja que respire un poquito",
    "qué intensidad, hagámosla más despacio",
    "estoy cargando paciencia... 3, 2, 1... casi",
    "pausa dramática, vuelvo en unos segundos",
    "me están dejando sin voz, denme un momentico",
    "ey, un momento, que me falta el aire",
    "me tomo un traguito de agua y les respondo",
    "que pereza, ya les respondo. Primero respiro",
    "uf, qué ritmo. Dame unos segundos para ponerme al día",
    "no tan rápido, que mis patitas no dan más",
    "dame chance, que estoy procesando lo anterior",
    "ya casi, ya casi. No desesperen",
    "voy lento pero seguro, espérenme un momentico",
    "estoy con el rate limit en la frente, denme unos segundos",
    "bajen un cambio, que voy a mil",
    "me dio un calambre en el hocico, espérame tantito",
    "esperen que se me cruzaron los cables",
    "momentico que voy por un tintico",
    "ando en el baño... digo, ocupado. Ya vuelvo",
    "paciencia, que lo bueno se hace esperar",
    "dame unos segundos, no soy Flash",
    "me tienen más cansado que perro en pleno sol",
    "ey, que estoy a medio proceso, deja respirar",
    "uy, qué afán. Dame un momentico",
    "tranquilos, que no me voy. Solo necesito un respiro",
    "estoy recargando baterías, un momentico",
    "calma, calma, que el que se afana se equivoca",
    "me atoré, dame unos segundos para desatorarme",
    "voy a mil y se me cayó la lengua. Un momento",
    "espérame tantico que me tiembla el hocico",
    "no me presionen, que soy delicado",
    "estoy tomando aire, denme dos segundos",
    "ahí voy, ahí voy, déjame terminar mi cosa",
    "ando saturado, regálame un momentico",
    "uno por uno, mis amores, que me abruman",
    "paren la moto, que ya les respondo",
    "me dejaron en visto a mí mismo. Dame un segundo",
    "dame un toque que estoy pensando",
    "ey, se me calentó el procesador. Espérame",
    "ando medio colapsado, ya les contesto",
    "qué ritmo, parceros. Dame un ratico para volver",
    "dame un momento, que estoy buscando mi paciencia",
    "estoy en modo siesta rápida, vuelvo en nada",
    "un momentico, me tienen girando como trompo",
    "me voy a tomar una pausa de unos segundos, no se pierdan",
    "esperen que me estoy acomodando el pelaje",
    "ey, calma, que el bot también se cansa",
    "dejame limpiar el hocico y vuelvo",
    "uf, no doy abasto. Dame unos segundos",
    "estoy lavándome las patitas, ya vuelvo",
    "denme chance, que me estoy organizando",
    "me estoy peinando la cola, un momento",
    "bro, uno a la vez, que se me cruzan las ideas",
    "voy a tardar un segundito, no se aburran",
    "ya los atiendo, estoy terminando una cosita",
    "ay no, qué avalancha. Espérame tantico",
    "dame un momentico que me falta sueño... digo, energía",
    "se me acabó la batería social, recargo en unos segundos",
    "necesito un segundo para ordenar mis pensamientos",
    "estoy a tope, deme un respiro y le contesto",
    "tantito, tantito, que me aturden",
    "voy por galletas y vuelvo, un momentico",
    "ando saturadito, ahorita les cuento",
    "pausa para hidratarse, vuelvo en unos segundos",
    "sin afán, sin afán, que ya los atiendo",
    "respiren conmigo: inhalar, exhalar. Ya vuelvo",
    "me quedé sin gasolina un momento, espérame",
    "calmita, calmita, que me van a dar un patatús",
    "me están dando duro, denme unos segunditos",
    "dame un segundo, que estoy en medio de una crisis existencial",
    "oigan, bajen la velocidad, que no soy Usain Bolt",
    "estoy a punto de responderte, solo un momentico",
    "ando más ocupado que un furro en una con, ya vuelvo",
    "un ratico, que me están dando muchas vueltas",
    "ya mismo, ya mismo. Estoy afinando la garganta",
    "denme un momentico, que estoy a media recarga",
    "tomo aire un segundo y sigo con ustedes",
    "uff, me dejaron agotado. Espérenme un poquito",
    "esperen un cachito, ando en lo mío",
];

/// Devuelve una frase de enfriamiento al azar.
pub fn random_cooldown_phrase() -> &'static str {
    PHRASES[rand::thread_rng().gen_range(0..PHRASES.len())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn frases_unicas_y_no_vacias() {
        let set: HashSet<_> = PHRASES.iter().collect();
        assert_eq!(set.len(), PHRASES.len());
        assert!(PHRASES.iter().all(|p| !p.trim().is_empty()));
    }

    #[test]
    fn devuelve_una_frase_de_la_lista() {
        assert!(PHRASES.contains(&random_cooldown_phrase()));
    }
}
