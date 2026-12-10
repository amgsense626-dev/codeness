//! Random word-slug generator — port of `src/utils/words.ts`.
//!
//! Legacy source: 800 lines, of which three literal word tables are the bulk
//! (ADJECTIVES `src/utils/words.ts:9`, NOUNS `src/utils/words.ts:235`, VERBS
//! `src/utils/words.ts:652`) plus the two exported builders at
//! `src/utils/words.ts:785` and `src/utils/words.ts:796`.
//!
//! Parity notes, all measured against the legacy file with bun (see
//! `.tmp-laneV-probe/probe.ts`):
//! - Table lengths are 219/409/109
//!   (adjectives/nouns/verbs) and contain DUPLICATE spellings
//!   (`cozy`, `eager`, `elegant`, `pebble`, `pearl`). Order is therefore load-bearing:
//!   index -> word is pinned exhaustively, not approximately.
//! - Every entry is `[a-z]+` only, so no word can introduce a stray `-` separator.
//! - The draw is one big-endian uint32 per picked word, folded with `% len`
//!   (`src/utils/words.ts:767`). This module injects the randomness instead of
//!   calling `crypto.randomBytes` so the builders are pure and testable.

/// One big-endian uint32 draw, mirroring the `randomBytes(4).readUInt32BE(0)` of
/// `src/utils/words.ts:767`. Each word the slug builders pick consumes exactly one call.
pub trait Rng {
    fn next_u32(&mut self) -> u32;
}

impl<F: FnMut() -> u32> Rng for F {
    fn next_u32(&mut self) -> u32 {
        self()
    }
}

/// The production draw source: one big-endian uint32 from the OS, matching
/// `crypto.randomBytes(4).readUInt32BE(0)` (`src/utils/words.ts:767`). If the
/// OS source fails, the low 32 bits of the clock keep slug generation working
/// rather than panicking; the fallback is only a uniqueness aid, never security.
pub struct SystemRng;

impl Rng for SystemRng {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0u8; 4];
        if getrandom::fill(&mut bytes).is_ok() {
            return u32::from_be_bytes(bytes);
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos() as u32)
            .unwrap_or(0)
    }
}

/// A scripted, deterministic draw sequence — for tests and callers that want to
/// reproduce a slug. Consumes draws in order; panics if the builder asks for more
/// draws than were scripted, which is itself a parity assertion.
pub struct ScriptedRng<'a> {
    draws: &'a [u32],
    next: usize,
}

impl<'a> ScriptedRng<'a> {
    pub fn new(draws: &'a [u32]) -> Self {
        Self { draws, next: 0 }
    }
}

impl Rng for ScriptedRng<'_> {
    fn next_u32(&mut self) -> u32 {
        let v = self
            .draws
            .get(self.next)
            .copied()
            .expect("ScriptedRng ran dry: the slug builder consumed more draws than scripted");
        self.next += 1;
        v
    }
}

/// Adjectives — `src/utils/words.ts:9` (`const ADJECTIVES`). Verbatim order and contents.
pub const ADJECTIVES: [&str; 219] = [
    "abundant",
    "ancient",
    "bright",
    "calm",
    "cheerful",
    "clever",
    "cozy",
    "curious",
    "dapper",
    "dazzling",
    "deep",
    "delightful",
    "eager",
    "elegant",
    "enchanted",
    "fancy",
    "fluffy",
    "gentle",
    "gleaming",
    "golden",
    "graceful",
    "happy",
    "hidden",
    "humble",
    "jolly",
    "joyful",
    "keen",
    "kind",
    "lively",
    "lovely",
    "lucky",
    "luminous",
    "magical",
    "majestic",
    "mellow",
    "merry",
    "mighty",
    "misty",
    "noble",
    "peaceful",
    "playful",
    "polished",
    "precious",
    "proud",
    "quiet",
    "quirky",
    "radiant",
    "rosy",
    "serene",
    "shiny",
    "silly",
    "sleepy",
    "smooth",
    "snazzy",
    "snug",
    "snuggly",
    "soft",
    "sparkling",
    "spicy",
    "splendid",
    "sprightly",
    "starry",
    "steady",
    "sunny",
    "swift",
    "tender",
    "tidy",
    "toasty",
    "tranquil",
    "twinkly",
    "valiant",
    "vast",
    "velvet",
    "vivid",
    "warm",
    "whimsical",
    "wild",
    "wise",
    "witty",
    "wondrous",
    "zany",
    "zesty",
    "zippy",
    "breezy",
    "bubbly",
    "buzzing",
    "cheeky",
    "cosmic",
    "cozy",
    "crispy",
    "crystalline",
    "cuddly",
    "drifting",
    "dreamy",
    "effervescent",
    "ethereal",
    "fizzy",
    "flickering",
    "floating",
    "floofy",
    "fluttering",
    "foamy",
    "frolicking",
    "fuzzy",
    "giggly",
    "glimmering",
    "glistening",
    "glittery",
    "glowing",
    "goofy",
    "groovy",
    "harmonic",
    "hazy",
    "humming",
    "iridescent",
    "jaunty",
    "jazzy",
    "jiggly",
    "melodic",
    "moonlit",
    "mossy",
    "nifty",
    "peppy",
    "prancy",
    "purrfect",
    "purring",
    "quizzical",
    "rippling",
    "rustling",
    "shimmering",
    "shimmying",
    "snappy",
    "snoopy",
    "squishy",
    "swirling",
    "ticklish",
    "tingly",
    "twinkling",
    "velvety",
    "wiggly",
    "wobbly",
    "woolly",
    "zazzy",
    "abstract",
    "adaptive",
    "agile",
    "async",
    "atomic",
    "binary",
    "cached",
    "compiled",
    "composed",
    "compressed",
    "concurrent",
    "cryptic",
    "curried",
    "declarative",
    "delegated",
    "distributed",
    "dynamic",
    "eager",
    "elegant",
    "encapsulated",
    "enumerated",
    "eventual",
    "expressive",
    "federated",
    "functional",
    "generic",
    "greedy",
    "hashed",
    "idempotent",
    "immutable",
    "imperative",
    "indexed",
    "inherited",
    "iterative",
    "lazy",
    "lexical",
    "linear",
    "linked",
    "logical",
    "memoized",
    "modular",
    "mutable",
    "nested",
    "optimized",
    "parallel",
    "parsed",
    "partitioned",
    "piped",
    "polymorphic",
    "pure",
    "reactive",
    "recursive",
    "refactored",
    "reflective",
    "replicated",
    "resilient",
    "robust",
    "scalable",
    "sequential",
    "serialized",
    "sharded",
    "sorted",
    "staged",
    "stateful",
    "stateless",
    "streamed",
    "structured",
    "synchronous",
    "synthetic",
    "temporal",
    "transient",
    "typed",
    "unified",
    "validated",
    "vectorized",
    "virtual",
];

/// Nouns — `src/utils/words.ts:235` (`const NOUNS`). Verbatim order and contents.
pub const NOUNS: [&str; 409] = [
    "aurora",
    "avalanche",
    "blossom",
    "breeze",
    "brook",
    "bubble",
    "canyon",
    "cascade",
    "cloud",
    "clover",
    "comet",
    "coral",
    "cosmos",
    "creek",
    "crescent",
    "crystal",
    "dawn",
    "dewdrop",
    "dusk",
    "eclipse",
    "ember",
    "feather",
    "fern",
    "firefly",
    "flame",
    "flurry",
    "fog",
    "forest",
    "frost",
    "galaxy",
    "garden",
    "glacier",
    "glade",
    "grove",
    "harbor",
    "horizon",
    "island",
    "lagoon",
    "lake",
    "leaf",
    "lightning",
    "meadow",
    "meteor",
    "mist",
    "moon",
    "moonbeam",
    "mountain",
    "nebula",
    "nova",
    "ocean",
    "orbit",
    "pebble",
    "petal",
    "pine",
    "planet",
    "pond",
    "puddle",
    "quasar",
    "rain",
    "rainbow",
    "reef",
    "ripple",
    "river",
    "shore",
    "sky",
    "snowflake",
    "spark",
    "spring",
    "star",
    "stardust",
    "starlight",
    "storm",
    "stream",
    "summit",
    "sun",
    "sunbeam",
    "sunrise",
    "sunset",
    "thunder",
    "tide",
    "twilight",
    "valley",
    "volcano",
    "waterfall",
    "wave",
    "willow",
    "wind",
    "alpaca",
    "axolotl",
    "badger",
    "bear",
    "beaver",
    "bee",
    "bird",
    "bumblebee",
    "bunny",
    "cat",
    "chipmunk",
    "crab",
    "crane",
    "deer",
    "dolphin",
    "dove",
    "dragon",
    "dragonfly",
    "duckling",
    "eagle",
    "elephant",
    "falcon",
    "finch",
    "flamingo",
    "fox",
    "frog",
    "giraffe",
    "goose",
    "hamster",
    "hare",
    "hedgehog",
    "hippo",
    "hummingbird",
    "jellyfish",
    "kitten",
    "koala",
    "ladybug",
    "lark",
    "lemur",
    "llama",
    "lobster",
    "lynx",
    "manatee",
    "meerkat",
    "moth",
    "narwhal",
    "newt",
    "octopus",
    "otter",
    "owl",
    "panda",
    "parrot",
    "peacock",
    "pelican",
    "penguin",
    "phoenix",
    "piglet",
    "platypus",
    "pony",
    "porcupine",
    "puffin",
    "puppy",
    "quail",
    "quokka",
    "rabbit",
    "raccoon",
    "raven",
    "robin",
    "salamander",
    "seahorse",
    "seal",
    "sloth",
    "snail",
    "sparrow",
    "sphinx",
    "squid",
    "squirrel",
    "starfish",
    "swan",
    "tiger",
    "toucan",
    "turtle",
    "unicorn",
    "walrus",
    "whale",
    "wolf",
    "wombat",
    "wren",
    "yeti",
    "zebra",
    "acorn",
    "anchor",
    "balloon",
    "beacon",
    "biscuit",
    "blanket",
    "bonbon",
    "book",
    "boot",
    "cake",
    "candle",
    "candy",
    "castle",
    "charm",
    "clock",
    "cocoa",
    "cookie",
    "crayon",
    "crown",
    "cupcake",
    "donut",
    "dream",
    "fairy",
    "fiddle",
    "flask",
    "flute",
    "fountain",
    "gadget",
    "gem",
    "gizmo",
    "globe",
    "goblet",
    "hammock",
    "harp",
    "haven",
    "hearth",
    "honey",
    "journal",
    "kazoo",
    "kettle",
    "key",
    "kite",
    "lantern",
    "lemon",
    "lighthouse",
    "locket",
    "lollipop",
    "mango",
    "map",
    "marble",
    "marshmallow",
    "melody",
    "mitten",
    "mochi",
    "muffin",
    "music",
    "nest",
    "noodle",
    "oasis",
    "origami",
    "pancake",
    "parasol",
    "peach",
    "pearl",
    "pebble",
    "pie",
    "pillow",
    "pinwheel",
    "pixel",
    "pizza",
    "plum",
    "popcorn",
    "pretzel",
    "prism",
    "pudding",
    "pumpkin",
    "puzzle",
    "quiche",
    "quill",
    "quilt",
    "riddle",
    "rocket",
    "rose",
    "scone",
    "scroll",
    "shell",
    "sketch",
    "snowglobe",
    "sonnet",
    "sparkle",
    "spindle",
    "sprout",
    "sundae",
    "swing",
    "taco",
    "teacup",
    "teapot",
    "thimble",
    "toast",
    "token",
    "tome",
    "tower",
    "treasure",
    "treehouse",
    "trinket",
    "truffle",
    "tulip",
    "umbrella",
    "waffle",
    "wand",
    "whisper",
    "whistle",
    "widget",
    "wreath",
    "zephyr",
    "abelson",
    "adleman",
    "aho",
    "allen",
    "babbage",
    "bachman",
    "backus",
    "barto",
    "bengio",
    "bentley",
    "blum",
    "boole",
    "brooks",
    "catmull",
    "cerf",
    "cherny",
    "church",
    "clarke",
    "cocke",
    "codd",
    "conway",
    "cook",
    "corbato",
    "cray",
    "curry",
    "dahl",
    "diffie",
    "dijkstra",
    "dongarra",
    "eich",
    "emerson",
    "engelbart",
    "feigenbaum",
    "floyd",
    "gosling",
    "graham",
    "gray",
    "hamming",
    "hanrahan",
    "hartmanis",
    "hejlsberg",
    "hellman",
    "hennessy",
    "hickey",
    "hinton",
    "hoare",
    "hollerith",
    "hopcroft",
    "hopper",
    "iverson",
    "kahan",
    "kahn",
    "karp",
    "kay",
    "kernighan",
    "knuth",
    "kurzweil",
    "lamport",
    "lampson",
    "lecun",
    "lerdorf",
    "liskov",
    "lovelace",
    "matsumoto",
    "mccarthy",
    "metcalfe",
    "micali",
    "milner",
    "minsky",
    "moler",
    "moore",
    "naur",
    "neumann",
    "newell",
    "nygaard",
    "papert",
    "parnas",
    "pascal",
    "patterson",
    "pearl",
    "perlis",
    "pike",
    "pnueli",
    "rabin",
    "reddy",
    "ritchie",
    "rivest",
    "rossum",
    "russell",
    "scott",
    "sedgewick",
    "shamir",
    "shannon",
    "sifakis",
    "simon",
    "stallman",
    "stearns",
    "steele",
    "stonebraker",
    "stroustrup",
    "sutherland",
    "sutton",
    "tarjan",
    "thacker",
    "thompson",
    "torvalds",
    "turing",
    "ullman",
    "valiant",
    "wadler",
    "wall",
    "wigderson",
    "wilkes",
    "wilkinson",
    "wirth",
    "wozniak",
    "yao",
];

/// Verbs — `src/utils/words.ts:652` (`const VERBS`). Verbatim order and contents.
pub const VERBS: [&str; 109] = [
    "baking",
    "beaming",
    "booping",
    "bouncing",
    "brewing",
    "bubbling",
    "chasing",
    "churning",
    "coalescing",
    "conjuring",
    "cooking",
    "crafting",
    "crunching",
    "cuddling",
    "dancing",
    "dazzling",
    "discovering",
    "doodling",
    "dreaming",
    "drifting",
    "enchanting",
    "exploring",
    "finding",
    "floating",
    "fluttering",
    "foraging",
    "forging",
    "frolicking",
    "gathering",
    "giggling",
    "gliding",
    "greeting",
    "growing",
    "hatching",
    "herding",
    "honking",
    "hopping",
    "hugging",
    "humming",
    "imagining",
    "inventing",
    "jingling",
    "juggling",
    "jumping",
    "kindling",
    "knitting",
    "launching",
    "leaping",
    "mapping",
    "marinating",
    "meandering",
    "mixing",
    "moseying",
    "munching",
    "napping",
    "nibbling",
    "noodling",
    "orbiting",
    "painting",
    "percolating",
    "petting",
    "plotting",
    "pondering",
    "popping",
    "prancing",
    "purring",
    "puzzling",
    "questing",
    "riding",
    "roaming",
    "rolling",
    "sauteeing",
    "scribbling",
    "seeking",
    "shimmying",
    "singing",
    "skipping",
    "sleeping",
    "snacking",
    "sniffing",
    "snuggling",
    "soaring",
    "sparking",
    "spinning",
    "splashing",
    "sprouting",
    "squishing",
    "stargazing",
    "stirring",
    "strolling",
    "swimming",
    "swinging",
    "tickling",
    "tinkering",
    "toasting",
    "tumbling",
    "twirling",
    "waddling",
    "wandering",
    "watching",
    "weaving",
    "whistling",
    "wibbling",
    "wiggling",
    "wishing",
    "wobbling",
    "wondering",
    "yawning",
    "zooming",
];

/// `randomInt(max)` — `src/utils/words.ts:767`: one uint32 draw folded with `% max`.
///
/// This is a bias-y modulo fold and legacy is bias-y the same way; the port keeps the
/// fold rather than a rejection sampler, because parity of output for a given draw is
/// the contract here.
fn random_int(max: usize, rng: &mut dyn Rng) -> usize {
    let value = rng.next_u32();
    (value as usize) % max
}

/// `pickRandom` — `src/utils/words.ts:777`.
fn pick_random<'a>(table: &'a [&'a str], rng: &mut dyn Rng) -> &'a str {
    let idx = random_int(table.len(), rng);
    table[idx]
}

/// `generateWordSlug()` — `src/utils/words.ts:785`: `"adjective-verb-noun"`.
///
/// Consumes exactly three draws, in adjective/verb/noun order.
/// Legacy example: `gleaming-brewing-phoenix`.
pub fn generate_word_slug<R: Rng>(rng: &mut R) -> String {
    let adjective = pick_random(ADJECTIVES.as_slice(), rng);
    let verb = pick_random(VERBS.as_slice(), rng);
    let noun = pick_random(NOUNS.as_slice(), rng);
    format!("{adjective}-{verb}-{noun}")
}

/// `generateShortWordSlug()` — `src/utils/words.ts:796`: `"adjective-noun"`.
///
/// Same first and third slots as the full slug but with NO verb, so it consumes two
/// draws. Legacy example: `cosmic-lighthouse`.
pub fn generate_short_word_slug<R: Rng>(rng: &mut R) -> String {
    let adjective = pick_random(ADJECTIVES.as_slice(), rng);
    let noun = pick_random(NOUNS.as_slice(), rng);
    format!("{adjective}-{noun}")
}
























































































































































































































































 
