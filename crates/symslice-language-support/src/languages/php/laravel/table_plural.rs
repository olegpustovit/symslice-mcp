// Rules from pluralizer 0.4.0 (Copyright 2022 pluralizer Developers).
// Licensed under Apache-2.0 or MIT, at your option.

use std::sync::LazyLock;

use regex::Regex;

pub(super) fn pluralize(word: &str) -> String {
    if word.is_empty()
        || UNCOUNTABLE_RULES.contains(&word)
        || IRREGULAR_RULES.iter().any(|&(_, plural)| word == plural)
    {
        return word.to_owned();
    }
    if let Some(&(_, plural)) = IRREGULAR_RULES
        .iter()
        .find(|&&(singular, _)| word == singular)
    {
        return plural.to_owned();
    }
    static RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        PLURAL_RULES
            .iter()
            .copied()
            .chain(
                UNCOUNTABLE_REGEX_RULES
                    .iter()
                    .map(|&pattern| (pattern, "$0")),
            )
            .rev()
            .map(|(pattern, replacement)| {
                (
                    Regex::new(pattern).expect("valid pluralization rule"),
                    replacement,
                )
            })
            .collect()
    });
    RULES
        .iter()
        .find_map(|(pattern, replacement)| {
            pattern
                .is_match(word)
                .then(|| pattern.replace(word, *replacement).into_owned())
        })
        .unwrap_or_else(|| word.to_owned())
}

/// Irregular rules
const IRREGULAR_RULES: &[(&str, &str)] = &[
    // Pronouns.
    ("I", "we"),
    ("me", "us"),
    ("he", "they"),
    ("she", "they"),
    ("them", "them"),
    ("myself", "ourselves"),
    ("yourself", "yourselves"),
    ("itself", "themselves"),
    ("herself", "themselves"),
    ("himself", "themselves"),
    ("themself", "themselves"),
    ("is", "are"),
    ("was", "were"),
    ("has", "have"),
    ("this", "these"),
    ("that", "those"),
    ("my", "our"),
    ("its", "their"),
    ("his", "their"),
    ("her", "their"),
    // Words ending in with a consonant and `o`.
    ("echo", "echoes"),
    ("dingo", "dingoes"),
    ("volcano", "volcanoes"),
    ("tornado", "tornadoes"),
    ("torpedo", "torpedoes"),
    // Ends with `us`.
    ("genus", "genera"),
    ("viscus", "viscera"),
    // Ends with `ma`.
    ("stigma", "stigmata"),
    ("stoma", "stomata"),
    ("dogma", "dogmata"),
    ("lemma", "lemmata"),
    ("schema", "schemata"),
    ("anathema", "anathemata"),
    // Other irregular rules.
    ("ox", "oxen"),
    ("axe", "axes"),
    ("die", "dice"),
    ("yes", "yeses"),
    ("foot", "feet"),
    ("eave", "eaves"),
    ("goose", "geese"),
    ("tooth", "teeth"),
    ("quiz", "quizzes"),
    ("human", "humans"),
    ("proof", "proofs"),
    ("carve", "carves"),
    ("valve", "valves"),
    ("looey", "looies"),
    ("thief", "thieves"),
    ("groove", "grooves"),
    ("pickaxe", "pickaxes"),
    ("passerby", "passersby"),
    ("canvas", "canvases"),
];

/// Pluralization rules
const PLURAL_RULES: &[(&str, &str)] = &[
    ("(?i)s?$", "s"),
    (r"(?i)[^\u0000-\u007F]$", "${0}"),
    (r"(?i)([^aeiou]ese)$", "${1}"),
    (r"(?i)(ax|test)is$", "${1}es"),
    (r"(?i)(alias|[^aou]us|t[lm]as|gas|ris)$", "${1}es"),
    (r"(?i)(e[mn]u)s?$", "${1}s"),
    (r"(?i)([^l]ias|[aeiou]las|[ejzr]as|[iu]am)$", "${1}"),
    (
        r"(?i)(alumn|syllab|vir|radi|nucle|fung|cact|stimul|termin|bacill|foc|uter|loc|strat)(?:us|i)$",
        "${1}i",
    ),
    (r"(?i)(alumn|alg|vertebr)(?:a|ae)$", "${1}ae"),
    (r"(?i)(seraph|cherub)(?:im)?$", "${1}im"),
    (r"(?i)(her|at|gr)o$", "${1}oes"),
    (
        r"(?i)(agend|addend|millenni|dat|extrem|bacteri|desiderat|strat|candelabr|errat|ov|symposi|curricul|automat|quor)(?:a|um)$",
        "${1}a",
    ),
    (
        r"(?i)(apheli|hyperbat|periheli|asyndet|noumen|phenomen|criteri|organ|prolegomen|hedr|automat)(?:a|on)$",
        "${1}a",
    ),
    (r"(?i)sis$", "ses"),
    (
        r"(?i)(?:(kni|wi|li)fe|(ar|l|ea|eo|oa|hoo)f)$",
        "${1}${2}ves",
    ),
    (r"(?i)([^aeiouy]|qu)y$", "${1}ies"),
    (r"(?i)([^ch][ieo][ln])ey$", "${1}ies"),
    (r"(?i)(x|ch|ss|sh|zz)$", "${1}es"),
    (
        r"(?i)(matr|cod|mur|sil|vert|ind|append)(?:ix|ex)$",
        "${1}ices",
    ),
    (r"(?i)\b((?:tit)?m|l)(?:ice|ouse)$", "${1}ice"),
    (r"(?i)(pe)(?:rson|ople)$", "${1}ople"),
    (r"(?i)(child)(?:ren)?$", "${1}ren"),
    (r"(?i)eaux$", "${0}"),
    (r"(?i)m[ae]n$", "men"),
    (r"(?i)^thou$", "you"),
];

const UNCOUNTABLE_RULES: &[&str] = &[
    // Singular words with no plurals.
    "adulthood",
    "advice",
    "agenda",
    "aid",
    "aircraft",
    "alcohol",
    "ammo",
    "analytics",
    "anime",
    "athletics",
    "audio",
    "bison",
    "blood",
    "bream",
    "buffalo",
    "butter",
    "carp",
    "cash",
    "chassis",
    "chess",
    "clothing",
    "cod",
    "commerce",
    "cooperation",
    "corps",
    "debris",
    "diabetes",
    "digestion",
    "elk",
    "energy",
    "equipment",
    "excretion",
    "expertise",
    "firmware",
    "flounder",
    "fun",
    "gallows",
    "garbage",
    "graffiti",
    "hardware",
    "headquarters",
    "health",
    "herpes",
    "highjinks",
    "homework",
    "housework",
    "information",
    "jeans",
    "justice",
    "kudos",
    "labour",
    "literature",
    "machinery",
    "mackerel",
    "mail",
    "media",
    "mews",
    "moose",
    "music",
    "mud",
    "manga",
    "news",
    "only",
    "personnel",
    "pike",
    "plankton",
    "pliers",
    "police",
    "pollution",
    "premises",
    "rain",
    "research",
    "rice",
    "salmon",
    "scissors",
    "series",
    "sewage",
    "shambles",
    "shrimp",
    "software",
    "staff",
    "swine",
    "tennis",
    "traffic",
    "transportation",
    "trout",
    "tuna",
    "wealth",
    "welfare",
    "whiting",
    "wildebeest",
    "wildlife",
    "you",
];

const UNCOUNTABLE_REGEX_RULES: &[&str] = &[
    "(?i)pok[eé]mon$",
    "(?i)[^aeiou]ese$", // "chinese", "japanese"
    "(?i)deer$",        // "deer", "reindeer"
    "(?i)fish$",        // "fish", "blowfish", "angelfish"
    "(?i)measles$",
    "(?i)o[iu]s$", // "carnivorous"
    "(?i)pox$",    // "chickpox", "smallpox"
    "(?i)sheep$",
];
