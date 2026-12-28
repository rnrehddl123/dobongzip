//! What a program was told to paint. Each of them writes it into its pictures in a way of its own. Here it gets the names that
//! Stable Diffusion WebUI has for everything, because most others understand those.

use std::collections::{HashMap, HashSet};

use dz_engine::lang::tr;

use crate::decode::LowestBits;
use crate::exif::{Exif, List, Value, COMMENT};
use crate::imageinfo::large;
use crate::inflate;
use crate::json::Json;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recipe {
    /// The program that has painted it.
    pub tool: String,
    pub prompt: String,
    pub negative: String,
    /// The most important ones first.
    pub settings: Vec<(String, String)>,
    /// Those that only some programs have.
    pub others: Vec<(String, String)>,
    /// All of it in the way that such programs can read again.
    pub text: String,
}

/// The settings that everybody asks for, in the order in which they are shown, with other names that they go by.
const USUAL: [(&str, &str); 12] = [
    ("Model", "model basemodel basemodelname modelname sdmodel sdmodelname usestablediffusionmodel ckptname modelweights"),
    ("Model hash", "modelhash basemodelhash sdmodelhash"),
    ("LoRA", "lora loras"),
    ("VAE", "vae vaename usevaemodel"),
    ("Sampler", "sampler samplername"),
    ("Schedule type", "scheduletype scheduler schedulertype noiseschedule"),
    ("Steps", "steps numinferencesteps"),
    ("CFG scale", "cfgscale cfg guidancescale scale"),
    ("Guidance", "guidance distilledcfgscale fluxguidancescale"),
    ("Seed", "seed"),
    ("Size", "size resolution"),
    ("Denoising strength", "denoisingstrength denoise strength promptstrength"),
];

/// What one of these settings is called here.
pub fn label(name: &str) -> &str {
    match name {
        "Model" => tr("모델", "Model"),
        "Model hash" => tr("모델 해시", "Model hash"),
        "Sampler" => tr("샘플러", "Sampler"),
        "Schedule type" => tr("스케줄러", "Scheduler"),
        "Steps" => tr("스텝", "Steps"),
        "CFG scale" => "CFG",
        "Guidance" => tr("가이던스", "Guidance"),
        "Seed" => tr("시드", "Seed"),
        "Size" => tr("크기", "Size"),
        "Denoising strength" => tr("디노이즈", "Denoise"),
        "Clip skip" => tr("CLIP 건너뛰기", "Clip skip"),
        other => other,
    }
}

/// Files of models lie in folders and have long endings. Neither says anything about them.
fn short_name(name: &str) -> &str {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let ending = [".safetensors", ".ckpt", ".gguf", ".sft", ".pth", ".pt", ".bin"].into_iter().find(|ending| name.to_ascii_lowercase().ends_with(ending));
    ending.map_or(name, |ending| &name[..name.len() - ending.len()])
}

/// "cfg_scale", "CFG scale" and "cfgScale" are the same.
fn plain_name(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Nobody writes more than this about a picture.
const LONGEST: usize = 8 << 20;
/// Nor so many things, which would all have to be shown.
const MOST: usize = 1000;
/// Nor so many lines, unless it is JSON.
const MOST_LINES: usize = 100_000;

fn is_usual(text: &str) -> bool {
    text.len() <= LONGEST
}

fn read_map(text: &str) -> Option<Json> {
    if is_usual(text) { Json::read_map(text) } else { None }
}

impl Recipe {
    /// Puts what is known about it in order. Names may be those of any program.
    fn new(tool: &str, prompt: String, negative: String, found: Vec<(String, String)>) -> Recipe {
        let mut recipe = Recipe { tool: tool.to_string(), prompt: prompt.trim().to_string(), negative: negative.trim().to_string(), ..Default::default() };
        let mut found: Vec<(String, String)> = found.into_iter().filter(|(_, value)| !value.trim().is_empty()).take(MOST).collect();
        for (name, others) in USUAL {
            // The best of its names comes first.
            let place = others.split(' ').find_map(|other| found.iter().position(|(own, _)| plain_name(own) == other));
            if let Some((_, value)) = place.map(|at| found.remove(at)) {
                let value = if name == "Model" { short_name(&value).to_string() } else { value };
                recipe.settings.push((name.to_string(), value));
            }
        }
        recipe.others = found;
        recipe.text = recipe.written();
        recipe
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.settings.iter().find(|(own, _)| own == name).map(|(_, value)| value.as_str())
    }

    fn written(&self) -> String {
        let mut text = self.prompt.clone();
        if !self.negative.is_empty() {
            text += &format!("\nNegative prompt: {}", self.negative);
        }
        // They expect the number of steps at the beginning.
        let (steps, rest): (Vec<_>, Vec<_>) = self.settings.iter().partition(|(name, _)| name == "Steps");
        let quoted = |value: &str| if value.contains([',', ':', '\n']) { format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ")) } else { value.to_string() };
        let settings: Vec<String> = steps.into_iter().chain(rest).chain(&self.others).map(|(name, value)| format!("{name}: {}", quoted(value))).collect();
        format!("{text}\n{}", settings.join(", ")).trim().to_string()
    }

    /// "DPM++ 2M · 30 steps · CFG 7 · Seed 1234"
    pub fn in_short(&self) -> String {
        let one = |name: &str| self.get(name).map(str::to_string);
        let parts = [
            one("Sampler"),
            one("Steps").map(|steps| format!("{} {steps}", label("Steps"))),
            one("CFG scale").map(|cfg| format!("CFG {cfg}")),
            one("Seed").map(|seed| format!("{} {seed}", label("Seed"))),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join("  ·  ")
    }

    fn is_empty(&self) -> bool {
        self.prompt.is_empty() && self.negative.is_empty() && self.settings.is_empty()
    }
}

/// Finds it among the texts in a PNG file, or in the notes that other pictures have.
pub fn read(texts: &[(String, String)], exif: Option<&Exif>) -> Option<Recipe> {
    let text = |name: &str| texts.iter().find(|(own, _)| own == name).map(|(_, text)| text.as_str()).filter(|text| is_usual(text));
    let map = |name: &str| read_map(text(name)?);
    let own_words = || {
        let words = text("parameters")?;
        read_map(words).map_or_else(|| Some(webui(words)), |map| settings_in(&map))
    };
    let invoke = || {
        let new = map("invokeai_metadata").map(|map| from_map(&map, "InvokeAI"));
        new.or_else(|| Some(old_invoke(&map("sd-metadata")?))).or_else(|| text("Dream").map(dream))
    };
    let novel = || {
        let map = map("Comment")?;
        if text("Software") == Some("NovelAI") { Some(novel_ai(&map, text("Source"))) } else { settings_in(&map) }
    };
    let comfy = || match map("prompt") {
        Some(map) => graph(&map),
        // A program that has a chunk for each of its settings.
        None => {
            let is_usual = texts.iter().map(|(_, text)| text.len()).sum::<usize>() <= LONGEST;
            text("prompt").filter(|_| is_usual && text("seed").is_some()).map(|_| from_map(&Json::Map(texts.iter().map(|(name, text)| (name.clone(), Json::Text(text.clone()))).collect()), "Easy Diffusion"))
        }
    };
    let in_comment = || read_comment(&exif?.text(List::Photo, COMMENT)?);
    // Pictures without chunks have the graph where others name the camera: "prompt:{…}".
    let in_notes = || {
        let written = exif?.notes.iter().filter_map(|note| if let Value::Text(text) = &note.value { Some(text) } else { None });
        written.filter_map(|text| after(text, "prompt:")).find_map(|text| graph(&read_map(text)?))
    };
    let midjourney = || {
        let (prompt, id) = text("Description")?.split_once("Job ID:")?;
        Some(Recipe::new("Midjourney", prompt.to_string(), String::new(), vec![("Job ID".into(), id.trim().into())]))
    };
    let ways: [&dyn Fn() -> Option<Recipe>; 7] = [&own_words, &invoke, &comfy, &novel, &in_comment, &in_notes, &midjourney];
    ways.iter().find_map(|way| way().filter(|recipe| !recipe.is_empty()))
}

/// The same for films, which have tags for it. Some programs write everything into the comment, with the graph as a text in there.
pub fn read_film(tags: &[(String, String)]) -> Option<Recipe> {
    let in_comment = || {
        let (_, comment) = tags.iter().find(|(name, _)| name == "comment")?;
        let Some(map) = read_map(comment) else { return read_beside(comment) };
        let inside = map.get("prompt").and_then(Json::text).and_then(read_map);
        inside.and_then(|inside| graph(&inside)).or_else(|| settings_in(&map))
    };
    read(tags, None).or_else(in_comment)
}

/// What follows after this word, whatever letters it is written with.
pub fn after<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let start = text.get(..word.len()).filter(|start| start.eq_ignore_ascii_case(word))?;
    Some(text[start.len()..].trim_start())
}

fn is_number(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
}

/// Of what somebody has written next to the picture, only what looks like settings.
pub fn read_beside(text: &str) -> Option<Recipe> {
    let has_number = |recipe: &Recipe, name: &str| recipe.get(name).is_some_and(is_number);
    Some(text).filter(|text| is_usual(text)).map(webui).filter(|recipe| has_number(recipe, "Steps") && (has_number(recipe, "Seed") || recipe.get("Sampler").is_some()))
}

/// The same for what is said about a picture where anybody may do that. "Model: Jane, Size: 30x40, Color: red" was written by a
/// photographer.
pub fn read_comment(text: &str) -> Option<Recipe> {
    let found = match read_map(text) {
        Some(map) => settings_in(&map),
        None => read_beside(text),
    };
    found.filter(|recipe| !recipe.is_empty())
}

/// Many websites throw away whatever is written beside the pixels, so some programs hide it in there once more. That may be all
/// the texts of a PNG file with their names, or only the one that WebUI writes.
pub fn hidden(bits: &LowestBits) -> Option<Vec<(String, String)>> {
    const HEAD: usize = 15 + 4;
    let head = bits.read(HEAD)?;
    let is_packed = match &head[..15] {
        b"stealth_pnginfo" | b"stealth_rgbinfo" => false,
        b"stealth_pngcomp" | b"stealth_rgbcomp" => true,
        _ => return None,
    };
    let length = Some(large(&head, 15, 4)? / 8).filter(|length| *length <= LONGEST)?;
    let data = bits.read(HEAD + length)?.split_off(HEAD);
    let text = String::from_utf8(if is_packed { inflate::gzip(&data, LONGEST)? } else { data }).ok()?;
    let named = read_map(&text).filter(|map| ["Comment", "parameters", "workflow"].iter().any(|name| map.get(name).is_some()));
    Some(match named {
        Some(map) => map.entries().iter().filter_map(|(name, value)| Some((name.clone(), value.plain()?))).collect(),
        None => vec![("parameters".to_string(), text)],
    })
}

// ---- text, as Stable Diffusion WebUI writes it ----

/// The prompt, what is not wanted, and at the end all settings in one line.
fn webui(text: &str) -> Recipe {
    let text = text.trim();
    let lines: Vec<&str> = text.lines().take(MOST_LINES).collect();
    // A prompt may have a colon as well, but not several names in a row, and it does not count steps.
    let is_settings = |all: &Vec<(String, String)>| all.len() >= 3 || all.first().is_some_and(|(name, value)| name == "Steps" && is_number(value));
    let settings_at = |at: usize| Some((at, pairs(lines[at]))).filter(|(_, all)| is_settings(all));
    // Nearly all programs begin it like this. Some write behind it what they have made the prompt from, and that may look like
    // settings as well: "Template: a {red|blue} hat, sharp: 1.2".
    let usual = lines.iter().rposition(|line| line.strip_prefix("Steps: ").is_some_and(is_number)).and_then(settings_at);
    let last = || lines.len().checked_sub(1).and_then(settings_at);
    let (place, mut settings) = usual.or_else(last).unwrap_or((lines.len(), Vec::new()));
    let (words, rest) = lines.split_at(place);
    for line in rest.iter().skip(1) {
        match (line.split_once(": ").filter(|(name, _)| is_name(name)), settings.last_mut()) {
            (Some((name, value)), _) => settings.push((name.to_string(), value.trim().to_string())),
            (None, Some((_, last))) => *last += &format!("\n{line}"),
            (None, None) => {}
        }
    }
    let place = words.iter().position(|line| after(line.trim_start(), "Negative prompt:").is_some());
    let (prompt, negative) = words.split_at(place.unwrap_or(words.len()));
    let negative = negative.join("\n");
    let negative = after(negative.trim_start(), "Negative prompt:").unwrap_or_default();
    let find = |name: &str| settings.iter().find(|(own, _)| own == name).map(|(_, value)| value.as_str());
    let tool = match (find("Version"), find("App")) {
        (_, Some(app)) => app.to_string(),
        (Some(version), _) if version.starts_with("ComfyUI") => "ComfyUI".to_string(),
        (Some(version), _) if version.starts_with('f') || version.contains("orge") || version.contains("neo") => "WebUI Forge".to_string(),
        (Some(_), _) => "WebUI (A1111)".to_string(),
        (None, _) => "Stable Diffusion".to_string(),
    };
    Recipe { text: text.to_string(), ..Recipe::new(&tool, prompt.join("\n"), negative.to_string(), settings) }
}

/// Whether a setting may be called like that. In "(sharp:1.2)", nothing is.
fn is_name(name: &str) -> bool {
    let is_whole = name.matches('(').count() == name.matches(')').count();
    is_whole && !name.is_empty() && name.len() < 60 && name.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '/' | '.' | '(' | ')' | '+' | '#'))
}

/// "Steps: 20, Lora hashes: \"a: 1, b: 2\", Civitai resources: [{…}]". Ends where something else begins.
fn pairs(line: &str) -> Vec<(String, String)> {
    let (mut found, mut rest) = (Vec::new(), line.trim());
    while !rest.is_empty() {
        let Some((name, after)) = rest.split_once(':') else { return found };
        let name = name.trim();
        if !is_name(name) {
            return found;
        }
        let after = after.trim_start();
        let end = end_of_value(after);
        let value = after[..end].trim();
        let value = match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            Some(quoted) => quoted.replace("\\\"", "\"").replace("\\\\", "\\"),
            None => value.to_string(),
        };
        found.push((name.to_string(), value));
        rest = after[end..].trim_start_matches(',').trim_start();
    }
    found
}

/// Commas in quotes and in brackets do not end it.
fn end_of_value(text: &str) -> usize {
    let nests = text.starts_with(['[', '{']);
    let (mut in_quotes, mut is_escaped, mut depth) = (false, false, 0i32);
    for (at, letter) in text.char_indices() {
        match letter {
            _ if is_escaped => is_escaped = false,
            '\\' if in_quotes => is_escaped = true,
            '"' if in_quotes || nests || at == 0 => in_quotes = !in_quotes,
            _ if in_quotes => {}
            '[' | '{' if nests => depth += 1,
            ']' | '}' if nests => depth -= 1,
            ',' if depth <= 0 => return at,
            _ => {}
        }
    }
    text.len()
}

// ---- JSON with one name for each setting ----

/// Says by what is in it who has written it.
fn settings_in(map: &Json) -> Option<Recipe> {
    if let Some(swarm) = map.get("sui_image_params") {
        return Some(from_map(swarm, "SwarmUI"));
    }
    if map.get("prompt").is_some_and(|prompt| matches!(prompt, Json::Map(_))) {
        return graph(map.get("prompt")?);
    }
    if is_graph(map) {
        return graph(map);
    }
    let software = map.get("software").and_then(Json::text);
    let is_fooocus = ["full_prompt", "metadata_scheme", "performance", "base_model_name", "Performance"].iter().any(|name| map.get(name).is_some());
    let tool = match software {
        Some(name) => name,
        None if is_fooocus => "Fooocus",
        // On an iPad, everything has to be short.
        None if map.get("c").is_some() && map.get("uc").is_some() => "Draw Things",
        None => "Stable Diffusion",
    };
    Some(from_map(map, tool)).filter(|recipe| !recipe.prompt.is_empty() && !recipe.settings.is_empty())
}

fn from_map(map: &Json, tool: &str) -> Recipe {
    const PROMPTS: [&str; 5] = ["prompt", "positiveprompt", "fullprompt", "c", "positive"];
    const NEGATIVES: [&str; 5] = ["negativeprompt", "uc", "negative", "fullnegativeprompt", "unconditional"];
    let entries: Vec<(String, &(String, Json))> = map.entries().iter().map(|entry| (plain_name(&entry.0), entry)).collect();
    let find = |names: &[&str]| names.iter().find_map(|wanted| entries.iter().find(|(own, _)| own == wanted)?.1 .1.plain());
    let (prompt, negative) = (find(&PROMPTS), find(&NEGATIVES));
    let mut found = Vec::new();
    if let (Some(width), Some(height)) = (find(&["width", "imagewidth"]), find(&["height", "imageheight"])) {
        found.push(("Size".to_string(), format!("{width}x{height}")));
    }
    let has_size = !found.is_empty();
    for (plain, (name, value)) in &entries {
        let is_words = PROMPTS[..2].contains(&plain.as_str()) || NEGATIVES[..2].contains(&plain.as_str()) || plain == "c";
        let is_size = matches!(plain.as_str(), "width" | "height" | "imagewidth" | "imageheight") || plain == "resolution" && has_size;
        if is_words || is_size {
            continue;
        }
        let value = match (plain.as_str(), value) {
            ("model" | "vae" | "basemodel", Json::Map(_)) => {
                if let Some(hash) = value.get("hash").and_then(Json::plain).filter(|_| plain == "model") {
                    found.push(("Model hash".to_string(), hash));
                }
                ["name", "model_name", "key"].iter().find_map(|name| value.get(name)?.plain())
            }
            ("lora" | "loras", Json::List(list)) => Some(list.iter().filter_map(lora).collect::<Vec<_>>().join(", ")),
            // "(1024, 1024)"
            ("resolution", _) => value.plain().map(|text| text.trim_matches(['(', ')']).replace(", ", "x")),
            _ => value.plain(),
        };
        found.extend(value.map(|value| (name.clone(), value)));
    }
    Recipe::new(tool, prompt.unwrap_or_default(), negative.unwrap_or_default(), found)
}

/// Names and weights are said in many ways.
fn lora(value: &Json) -> Option<String> {
    let named = |value: &Json| {
        let name = ["name", "model_name", "lora_name", "lora", "file"].iter().find_map(|name| match value.get(name)? {
            inner @ Json::Map(_) => ["name", "model_name"].iter().find_map(|name| inner.get(name)?.plain()),
            other => other.plain(),
        });
        let weight = ["weight", "strength", "strength_model"].iter().find_map(|name| value.get(name)?.plain());
        Some((name?, weight))
    };
    let (name, weight) = match value {
        Json::Map(_) => named(value).or_else(|| named(value.get("model")?).map(|(name, _)| (name, value.get("weight").and_then(Json::plain))))?,
        Json::List(both) => (both.iter().find_map(Json::text)?.to_string(), both.iter().find(|v| matches!(v, Json::Number(_))).and_then(Json::plain)),
        other => (other.plain()?, None),
    };
    let name = short_name(&name).to_string();
    Some(weight.map_or(name.clone(), |weight| format!("{name}:{weight}")))
}

// ---- NovelAI and InvokeAI ----

fn novel_ai(map: &Json, source: Option<&str>) -> Recipe {
    let mut recipe = from_map(map, "NovelAI");
    // Newer versions let every person in the picture have words of their own.
    let people = |name: &str| {
        let caption = map.get(name).and_then(|prompt| prompt.get("caption"));
        let list = caption.and_then(|caption| caption.get("char_captions")).map(Json::list).unwrap_or_default();
        list.iter().filter_map(|one| one.get("char_caption")?.plain()).collect::<Vec<_>>()
    };
    for (words, more) in [(&mut recipe.prompt, people("v4_prompt")), (&mut recipe.negative, people("v4_negative_prompt"))] {
        for (i, one) in more.iter().enumerate() {
            *words += &format!("\n| {}: {one}", i + 1);
        }
    }
    if let Some(source) = source.filter(|_| recipe.get("Model").is_none()) {
        recipe.settings.insert(0, ("Model".to_string(), source.trim().to_string()));
    }
    recipe.text = recipe.written();
    recipe
}

fn old_invoke(map: &Json) -> Recipe {
    let Some(image) = map.get("image") else { return from_map(map, "InvokeAI") };
    let mut entries = image.entries().to_vec();
    if let Some((_, prompt)) = entries.iter_mut().find(|(name, _)| name == "prompt") {
        if !prompt.list().is_empty() {
            *prompt = Json::Text(prompt.list().iter().filter_map(|part| part.get("prompt")?.plain()).collect::<Vec<_>>().join(", "));
        }
    }
    entries.extend(["model_weights", "model_hash"].iter().filter_map(|name| Some((name.to_string(), map.get(name)?.clone()))));
    from_map(&Json::Map(entries), "InvokeAI")
}

/// "a cat [dog]" -s 50 -S 1234 -W 512 -H 512 -C 7.5 -A k_lms
fn dream(line: &str) -> Recipe {
    let line = line.trim();
    let (prompt, rest) = match line.strip_prefix('"').and_then(|rest| rest.split_once("\" ")) {
        Some(both) => both,
        None => line.split_once(" -s ").map_or((line, ""), |(prompt, _)| (prompt, &line[prompt.len()..])),
    };
    let words: Vec<&str> = rest.split_whitespace().collect();
    let find = |flag: &str| words.iter().enumerate().find_map(|(i, word)| {
        let value = word.strip_prefix(flag)?;
        Some(if value.is_empty() { words.get(i + 1)?.to_string() } else { value.to_string() }).filter(|value| !value.starts_with('-'))
    });
    let mut found = Vec::new();
    for (name, flag) in [("Steps", "-s"), ("Seed", "-S"), ("CFG scale", "-C"), ("Sampler", "-A")] {
        found.extend(find(flag).map(|value| (name.to_string(), value)));
    }
    if let (Some(width), Some(height)) = (find("-W"), find("-H")) {
        found.push(("Size".to_string(), format!("{width}x{height}")));
    }
    Recipe::new("InvokeAI", prompt.trim_matches('"').to_string(), String::new(), found)
}

// ---- ComfyUI ----

/// A graph of small steps. What was asked for is found by going from the one that paints back to where everything comes from.
struct Graph<'a> {
    /// In the order in which they are written.
    all: Vec<Node<'a>>,
    by_name: HashMap<&'a str, Node<'a>>,
}

/// One of the steps.
#[derive(Clone, Copy)]
struct Node<'a> {
    kind: &'a str,
    inputs: &'a [(String, Json)],
}

/// No way through a graph is longer than this.
const DEEPEST: usize = 60;
/// Nor is a picture painted more often.
const MOST_ROUNDS: usize = 50;
/// Nor does anything lead to so many others, or anybody ask for so many things.
const MOST_INPUTS: usize = 1000;
const MOST_WORDS: usize = 400;
/// Nor is any single setting this long. Very many steps could take theirs from the same text.
const LONGEST_VALUE: usize = 1000;

fn is_graph(map: &Json) -> bool {
    !map.entries().is_empty() && map.entries().iter().any(|(_, node)| node.get("class_type").is_some() && node.get("inputs").is_some())
}

impl<'a> Node<'a> {
    fn new(node: &'a Json) -> Node<'a> {
        let inputs = node.get("inputs").map(Json::entries).unwrap_or_default();
        Node { kind: node.get("class_type").and_then(Json::text).unwrap_or_default(), inputs: &inputs[..inputs.len().min(MOST_INPUTS)] }
    }

    fn input(self, name: &str) -> Option<&'a Json> {
        self.inputs.iter().find(|(own, _)| own == name).map(|(_, value)| value)
    }

    fn text(self, name: &str) -> Option<&'a str> {
        self.input(name)?.text()
    }
}

/// The name of the node that something comes from. The number of the output follows.
fn link(value: &Json) -> Option<&str> {
    match value.list() {
        [Json::Text(id) | Json::Number(id), Json::Number(_)] => Some(id),
        _ => None,
    }
}

impl<'a> Graph<'a> {
    fn new(nodes: &'a [(String, Json)]) -> Graph<'a> {
        let all: Vec<Node> = nodes.iter().map(|(_, node)| Node::new(node)).collect();
        // Of two with the same name, the first one counts.
        let by_name = nodes.iter().zip(&all).rev().map(|((name, _), node)| (name.as_str(), *node)).collect();
        Graph { all, by_name }
    }

    fn node(&self, id: &str) -> Option<Node<'a>> {
        self.by_name.get(id).copied()
    }

    fn source(&self, node: Node<'a>, name: &str) -> Option<Node<'a>> {
        self.node(link(node.input(name)?)?)
    }

    fn paints(node: Node) -> bool {
        let has = |name: &str| node.input(name).is_some();
        ["steps", "sigmas", "sampler_name", "guider"].iter().any(|name| has(name)) && (has("latent_image") || has("positive") || has("guider"))
    }

    /// Whether another node that paints comes before this one.
    fn follows_another(&self, node: Node<'a>) -> bool {
        let (mut open, mut seen) = (vec![node], HashSet::new());
        while let Some(node) = open.pop() {
            for id in node.inputs.iter().filter_map(|(_, value)| link(value)) {
                if let Some(before) = self.node(id).filter(|_| seen.insert(id)) {
                    if Graph::paints(before) && before.input("latent_image").is_some() {
                        return true;
                    }
                    open.push(before);
                }
            }
        }
        false
    }

    /// A single value. If it comes from another node, that one usually has nothing else.
    fn value(&self, node: Node<'a>, name: &str) -> Option<String> {
        const NAMES: [&str; 12] = ["value", "seed", "noise_seed", "int", "float", "number", "Number", "string", "text", "sampler_name", "scheduler", "a"];
        let mut value = node.input(name)?;
        for _ in 0..DEEPEST {
            let Some(id) = link(value) else { return value.plain().filter(|value| value.len() <= LONGEST_VALUE) };
            let source = self.node(id)?;
            value = source.input(name).or_else(|| NAMES.iter().find_map(|name| source.input(name)))?;
        }
        None
    }

    /// Everything that is said to the model on one side, the wanted or the unwanted one.
    fn words(&self, id: &str, wanted: bool, seen: &mut Vec<String>, found: &mut Vec<String>) {
        let Some(node) = self.node(id).filter(|_| seen.len() < MOST_WORDS && !seen.iter().any(|s| s == id)) else { return };
        seen.push(id.to_string());
        // Somebody has said on purpose that there is nothing.
        if node.kind.contains("ZeroOut") {
            return;
        }
        // Words that were chosen by chance, and where they were chosen from.
        if let Some(text) = node.input("populated_text").and_then(Json::plain) {
            return found.push(text);
        }
        for (name, value) in node.inputs {
            if found.len() >= MOST_WORDS {
                return;
            }
            let name = name.to_lowercase();
            let is_other_side = name.contains(if wanted { "negative" } else { "positive" });
            let is_text = ["text", "string", "prompt", "clip_l", "clip_g", "t5xxl", "llama"].iter().any(|word| name.contains(word)) || name == "value";
            let leads_on = is_text || ["conditioning", "positive", "negative", "cond", "guider"].iter().any(|word| name.contains(word));
            match value {
                _ if is_other_side => {}
                Json::Text(text) if is_text && !text.trim().is_empty() && !found.iter().any(|f| f == text.trim()) => found.push(text.trim().to_string()),
                value if leads_on => {
                    if let Some(next) = link(value) {
                        self.words(next, wanted, seen, found);
                    }
                }
                _ => {}
            }
        }
    }

    fn side(&self, painter: Node<'a>, wanted: bool) -> String {
        let name = if wanted { "positive" } else { "negative" };
        let guider = self.source(painter, "guider").unwrap_or(painter);
        let start = guider.input(name).or_else(|| guider.input("conditioning").filter(|_| wanted)).or_else(|| guider.input("cond1").filter(|_| wanted));
        let mut found = Vec::new();
        match start {
            Some(Json::Text(text)) => found.push(text.clone()),
            Some(value) => {
                if let Some(id) = link(value) {
                    self.words(id, wanted, &mut Vec::new(), &mut found);
                }
            }
            None => {}
        }
        found.join("\n")
    }

    /// The model that paints, and what was added to it on the way.
    fn model(&self, painter: Node<'a>) -> (Option<String>, Vec<String>) {
        const FILES: [&str; 6] = ["ckpt_name", "unet_name", "model_name", "gguf_name", "diffusion_model", "base_ckpt_name"];
        let file = |node: Node| FILES.iter().find_map(|name| node.text(name).map(|text| short_name(text).to_string()));
        let mut loras = Vec::new();
        let start = [painter, self.source(painter, "guider").unwrap_or(painter), self.source(painter, "sigmas").unwrap_or(painter)];
        let mut next = start.into_iter().find_map(|node| self.source(node, "model"));
        // One that comes again has already said what it adds.
        let mut seen = HashSet::new();
        while let Some(node) = next.filter(|node| seen.len() < DEEPEST && seen.insert(node.inputs.as_ptr())) {
            if let Some(name) = node.text("lora_name") {
                let weight = self.value(node, "strength_model").or_else(|| self.value(node, "strength"));
                loras.push(weight.map_or(short_name(name).to_string(), |weight| format!("{}:{weight}", short_name(name))));
            }
            // Some hold several of them, each of which can be turned off.
            let more = node.inputs.iter().filter(|(name, value)| name.starts_with("lora_") && value.get("on") != Some(&Json::Bool(false)));
            loras.extend(more.filter_map(|(_, value)| lora(value).filter(|_| matches!(value, Json::Map(_)))));
            if let Some(name) = file(node) {
                loras.reverse();
                return (Some(name), loras);
            }
            next = self.source(node, "model").or_else(|| node.inputs.iter().filter(|(name, _)| name.contains("model")).find_map(|(_, value)| self.node(link(value)?)));
        }
        loras.reverse();
        (self.all.iter().find_map(|node| file(*node)), loras)
    }

    fn size(&self, painter: Node<'a>) -> Option<String> {
        let mut node = self.source(painter, "latent_image").or_else(|| self.source(painter, "latent"))?;
        for _ in 0..DEEPEST {
            if let (Some(width), Some(height)) = (self.value(node, "width"), self.value(node, "height")) {
                return Some(format!("{width}x{height}"));
            }
            node = ["samples", "latent", "latent_image", "pixels"].iter().find_map(|name| self.source(node, name))?;
        }
        None
    }
}

fn graph(map: &Json) -> Option<Recipe> {
    if !is_graph(map) {
        return None;
    }
    let graph = Graph::new(map.entries());
    let all = || graph.all.iter().copied().filter(|node| Graph::paints(*node));
    // The first one decides what the picture is. Those after it only make it larger or finer.
    let first = || all().filter(|node| node.input("latent_image").is_some()).take(MOST_ROUNDS).find(|node| !graph.follows_another(*node));
    let Some(painter) = first().or_else(|| all().next()) else { return Some(Recipe::new("ComfyUI", String::new(), String::new(), Vec::new())) };
    let from = |names: &[(&str, &str)]| {
        names.iter().find_map(|(place, name)| {
            let node = if place.is_empty() { Some(painter) } else { graph.source(painter, place) }?;
            graph.value(node, name)
        })
    };
    let (model, loras) = graph.model(painter);
    let anywhere = |name: &str| graph.all.iter().filter(|node| node.input(name).is_some()).take(MOST_ROUNDS).find_map(|node| graph.value(*node, name));
    let found = [
        ("Model", model),
        ("LoRA", Some(loras.join(", "))),
        ("VAE", graph.all.iter().find_map(|node| node.text("vae_name").map(|name| short_name(name).to_string()))),
        ("Sampler", from(&[("", "sampler_name"), ("sampler", "sampler_name")])),
        ("Schedule type", from(&[("", "scheduler"), ("sigmas", "scheduler")])),
        ("Steps", from(&[("", "steps"), ("sigmas", "steps")])),
        ("CFG scale", from(&[("", "cfg"), ("guider", "cfg")])),
        ("Guidance", anywhere("guidance")),
        ("Seed", from(&[("", "seed"), ("", "noise_seed"), ("noise", "noise_seed"), ("noise", "seed")])),
        ("Size", graph.size(painter)),
        ("Denoising strength", from(&[("", "denoise"), ("sigmas", "denoise")]).filter(|part| part != "1")),
    ];
    let found = found.into_iter().filter_map(|(name, value)| Some((name.to_string(), value?))).collect();
    Some(Recipe::new("ComfyUI", graph.side(painter, true), graph.side(painter, false), found))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn texts(all: &[(&str, &str)]) -> Vec<(String, String)> {
        all.iter().map(|(name, text)| (name.to_string(), text.to_string())).collect()
    }

    fn of(all: &[(&str, &str)]) -> Recipe {
        read(&texts(all), None).unwrap()
    }

    fn settings(recipe: &Recipe) -> Vec<(&str, &str)> {
        recipe.settings.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect()
    }

    /// Whoever copies all of it gets everything that is to be seen, and other programs can read it again.
    fn check_copy(recipe: &Recipe) {
        let again = webui(&recipe.text);
        assert_eq!((again.prompt, again.negative), (recipe.prompt.clone(), recipe.negative.clone()), "{}", recipe.text);
        assert_eq!((again.settings, again.others), (recipe.settings.clone(), recipe.others.clone()), "{}", recipe.text);
    }

    pub const WEBUI: &str = "masterpiece, (best quality:1.2), 1girl,\nlooking at viewer: smile <lora:style:0.8>\nNegative prompt: lowres, bad hands,\ntext\n\
                             Steps: 28, Sampler: DPM++ 2M, Schedule type: Karras, CFG scale: 7, Seed: 1234567890123, Size: 832x1216, Model hash: 67ab2fd8ec, \
                             Model: animagineXL40, Lora hashes: \"style: 0123, other: 4567\", Civitai resources: [{\"type\":\"checkpoint\",\"id\":1}], Version: v1.10.1";

    #[test]
    fn webui_writes_text() {
        let recipe = of(&[("parameters", WEBUI)]);
        assert_eq!(recipe.prompt, "masterpiece, (best quality:1.2), 1girl,\nlooking at viewer: smile <lora:style:0.8>");
        assert_eq!(recipe.negative, "lowres, bad hands,\ntext");
        let expected = [
            ("Model", "animagineXL40"),
            ("Model hash", "67ab2fd8ec"),
            ("Sampler", "DPM++ 2M"),
            ("Schedule type", "Karras"),
            ("Steps", "28"),
            ("CFG scale", "7"),
            ("Seed", "1234567890123"),
            ("Size", "832x1216"),
        ];
        assert_eq!(settings(&recipe), expected);
        assert_eq!(recipe.others[0], ("Lora hashes".to_string(), "style: 0123, other: 4567".to_string()));
        assert_eq!(recipe.others[1].1, "[{\"type\":\"checkpoint\",\"id\":1}]");
        // Whoever copies all of it gets every letter.
        assert_eq!((recipe.tool.as_str(), recipe.text.as_str()), ("WebUI (A1111)", WEBUI));
        assert_eq!(recipe.in_short(), "DPM++ 2M  ·  스텝 28  ·  CFG 7  ·  시드 1234567890123");

        // Only words, no words at all, and other programs that write the same.
        let only = of(&[("parameters", "a cat: sitting, on: a mat")]);
        assert_eq!((only.prompt.as_str(), only.settings.len(), only.tool.as_str()), ("a cat: sitting, on: a mat", 0, "Stable Diffusion"));
        assert_eq!(settings(&of(&[("parameters", "Steps: 4")])), [("Steps", "4")]);
        for (version, tool) in [("f2.0.1v1.10.1-previous-313", "WebUI Forge"), ("ComfyUI", "ComfyUI")] {
            assert_eq!(of(&[("parameters", &format!("a\nSteps: 4, Seed: 1, Version: {version}"))]).tool, tool);
        }
        assert_eq!(read(&texts(&[("parameters", " ")]), None), None);
        // Other things may stand behind the settings.
        let more = of(&[("parameters", &format!("{WEBUI}\nTemplate: a {{red|blue}} hat,\n{{sun|moon}}\nNegative Template: lowres: 1.2"))]);
        assert_eq!((more.prompt.as_str(), more.negative.as_str(), settings(&more)), (recipe.prompt.as_str(), recipe.negative.as_str(), expected.to_vec()));
        assert_eq!(more.others[more.others.len() - 2..], [("Template".to_string(), "a {red|blue} hat,\n{sun|moon}".to_string()), ("Negative Template".to_string(), "lowres: 1.2".to_string())]);
        // They may look like settings themselves.
        for words in ["(lowres:1.2), (bad hands:1.1), (text:1.3), (blurry:1.4)", "lowres:1.2, bad hands:1.1, text:1.3"] {
            let more = of(&[("parameters", &format!("{WEBUI}\nNegative Template: {words}"))]);
            assert_eq!((more.negative.as_str(), settings(&more)), (recipe.negative.as_str(), expected.to_vec()), "{words}");
            assert_eq!(more.others.last(), Some(&("Negative Template".to_string(), words.to_string())));
        }
        // So may a prompt that says how much its words count.
        let weighted = "1girl,\n(best quality:1.2), (sharp:1.1), (detail:1.3)";
        assert_eq!(of(&[("parameters", weighted)]).prompt, weighted);
        // Those that begin like that are part of the words if there is nothing else.
        assert_eq!(of(&[("parameters", "a cat\nSteps to heaven\nTemplate: b")]).prompt, "a cat\nSteps to heaven\nTemplate: b");
        // Nor are they settings if nobody counts them.
        let stairs = of(&[("parameters", "a cat\nSteps: up to the temple, light: soft, mood: calm\nat night\nSampler: Euler a, Seed: 1, Size: 512x512")]);
        assert_eq!((stairs.prompt.lines().count(), stairs.get("Steps"), stairs.get("Seed")), (3, None, Some("1")));
        assert_eq!(of(&[("parameters", "a cat\nSteps: up to the temple")]).settings, []);
        // What is written by us can be read again.
        check_copy(&Recipe { text: recipe.written(), ..recipe });
    }

    #[test]
    fn texts_beside_a_picture_have_to_look_like_it() {
        assert!(read_beside(WEBUI).is_some());
        for text in ["", "1girl, solo, smile", "오늘 산에 다녀왔다: 좋았다, 또: 가자, 셋: 넷", "Steps: many", "Steps: many, Seed: planted, Sampler: none"] {
            assert_eq!(read_beside(text), None, "{text}");
        }
    }

    /// The graph that everybody begins with, a second round at a larger size, two additions to the model, and words that come
    /// from another node.
    pub const COMFY: &str = r#"{
        "3": {"class_type": "KSampler", "inputs": {"seed": ["20", 0], "steps": 30, "cfg": 5.5, "sampler_name": "euler_ancestral", "scheduler": "karras",
              "denoise": 1.0, "model": ["11", 0], "positive": ["30", 0], "negative": ["30", 1], "latent_image": ["5", 0]}},
        "9": {"class_type": "KSampler", "inputs": {"seed": 5, "steps": 12, "cfg": 4, "sampler_name": "dpmpp_2m", "scheduler": "normal", "denoise": 0.45,
              "model": ["11", 0], "positive": ["6", 0], "negative": ["7", 0], "latent_image": ["8", 0]}},
        "8": {"class_type": "LatentUpscale", "inputs": {"samples": ["3", 0], "width": 1664, "height": 2432}},
        "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "SDXL\\waiNSFW_v14.safetensors"}},
        "10": {"class_type": "LoraLoader", "inputs": {"lora_name": "detail.safetensors", "strength_model": 0.7000000000000001, "strength_clip": 1, "model": ["4", 0], "clip": ["4", 1]}},
        "11": {"class_type": "Power Lora Loader (rgthree)", "inputs": {"lora_1": {"on": true, "lora": "style.safetensors", "strength": 1.0},
               "lora_2": {"on": false, "lora": "off.safetensors", "strength": 1}, "model": ["10", 0]}},
        "5": {"class_type": "EmptyLatentImage", "inputs": {"width": 832, "height": 1216, "batch_size": 1}},
        "6": {"class_type": "CLIPTextEncode", "inputs": {"text": ["21", 0], "clip": ["10", 1]}},
        "7": {"class_type": "CLIPTextEncode", "inputs": {"text": "lowres, \"bad\"", "clip": ["10", 1]}},
        "20": {"class_type": "Seed (rgthree)", "inputs": {"seed": 987654321098765}},
        "21": {"class_type": "StringConcatenate", "inputs": {"string_a": "도봉산,", "string_b": ["22", 0], "delimiter": " "}},
        "22": {"class_type": "PrimitiveStringMultiline", "inputs": {"value": "sunrise"}},
        "30": {"class_type": "ControlNetApplyAdvanced", "inputs": {"strength": 0.5, "positive": ["6", 0], "negative": ["7", 0], "control_net": ["31", 0], "image": ["32", 0]}},
        "31": {"class_type": "ControlNetLoader", "inputs": {"control_net_name": "canny.safetensors"}},
        "32": {"class_type": "LoadImage", "inputs": {"image": "a.png"}, "is_changed": [NaN]},
        "40": {"class_type": "VAELoader", "inputs": {"vae_name": "sdxl_vae.safetensors"}}
    }"#;

    #[test]
    fn comfy_writes_a_graph() {
        let expected = [
            ("Model", "waiNSFW_v14"),
            ("LoRA", "detail:0.7, style:1"),
            ("VAE", "sdxl_vae"),
            ("Sampler", "euler_ancestral"),
            ("Schedule type", "karras"),
            ("Steps", "30"),
            ("CFG scale", "5.5"),
            ("Seed", "987654321098765"),
            ("Size", "832x1216"),
        ];
        let recipe = of(&[("workflow", "{}"), ("prompt", COMFY)]);
        assert_eq!((recipe.tool.as_str(), recipe.prompt.as_str(), recipe.negative.as_str()), ("ComfyUI", "도봉산,\nsunrise", "lowres, \"bad\""));
        assert_eq!(settings(&recipe), expected);
        check_copy(&recipe);
        assert!(recipe.text.starts_with("도봉산,\nsunrise\nNegative prompt: lowres, \"bad\"\nSteps: 30, Model: waiNSFW_v14, LoRA: \"detail:0.7, style:1\""), "{}", recipe.text);

        // Newer models are asked in more pieces, and have no words that are not wanted.
        let flux = r#"{
            "1": {"class_type": "SamplerCustomAdvanced", "inputs": {"noise": ["2", 0], "guider": ["3", 0], "sampler": ["4", 0], "sigmas": ["5", 0], "latent_image": ["6", 0]}},
            "2": {"class_type": "RandomNoise", "inputs": {"noise_seed": 42}},
            "3": {"class_type": "BasicGuider", "inputs": {"model": ["7", 0], "conditioning": ["8", 0]}},
            "4": {"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler"}},
            "5": {"class_type": "BasicScheduler", "inputs": {"scheduler": "simple", "steps": 20, "denoise": 1, "model": ["7", 0]}},
            "6": {"class_type": "EmptySD3LatentImage", "inputs": {"width": ["10", 0], "height": 1024, "batch_size": 1}},
            "7": {"class_type": "UNETLoader", "inputs": {"unet_name": "flux1-dev.safetensors", "weight_dtype": "default"}},
            "8": {"class_type": "FluxGuidance", "inputs": {"guidance": 3.5, "conditioning": ["9", 0]}},
            "9": {"class_type": "CLIPTextEncodeFlux", "inputs": {"clip_l": "a fox", "t5xxl": "a fox", "guidance": 3.5, "clip": ["11", 0]}},
            "10": {"class_type": "PrimitiveInt", "inputs": {"value": 768}}
        }"#;
        let recipe = of(&[("prompt", flux)]);
        assert_eq!((recipe.prompt.as_str(), recipe.negative.as_str()), ("a fox", ""));
        assert_eq!(settings(&recipe), [("Model", "flux1-dev"), ("Sampler", "euler"), ("Schedule type", "simple"), ("Steps", "20"), ("Guidance", "3.5"), ("Seed", "42"), ("Size", "768x1024")]);

        // A side that is nothing on purpose, a graph that goes in circles, and one that paints nothing.
        let zero = COMFY.replace(r#""class_type": "CLIPTextEncode", "inputs": {"text": "lowres"#, r#""class_type": "ConditioningZeroOut", "inputs": {"text": "lowres"#);
        assert_eq!(of(&[("prompt", &zero)]).negative, "");
        let circle = COMFY.replace(r#""string_b": ["22", 0]"#, r#""string_b": ["21", 0]"#).replace(r#""samples": ["3", 0]"#, r#""samples": ["8", 0]"#).replace(r#""model": ["4", 0]"#, r#""model": ["11", 0]"#);
        let round = of(&[("prompt", &circle)]);
        assert_eq!((round.prompt.as_str(), round.get("LoRA"), round.get("Model")), ("도봉산,", Some("detail:0.7, style:1"), Some("waiNSFW_v14")));
        assert_eq!(read(&texts(&[("prompt", r#"{"1": {"class_type": "LoadImage", "inputs": {"image": "a.png"}}}"#)]), None), None);
    }

    /// Somebody may want to keep this program busy for ever.
    #[test]
    fn endless_graphs_come_to_an_end() {
        const COUNT: usize = 20_000;
        // Many that paint, each of them at the end of one long way.
        let steps = (0..COUNT).map(|i| format!(r#""{i}": {{"class_type": "a", "inputs": {{"samples": ["{}", 0]}}}}"#, i + 1));
        let painters = (0..COUNT).map(|i| format!(r#""p{i}": {{"class_type": "KSampler", "inputs": {{"steps": {i}, "positive": ["0", 0], "latent_image": ["0", 0]}}}}"#));
        let text = format!("{{{}}}", steps.chain(painters).collect::<Vec<_>>().join(","));
        assert_eq!(of(&[("prompt", &text)]).get("Steps"), Some("0"));
        // Of two nodes with the same name, the first one counts, and nobody reads thousands of settings.
        let twice = r#"{"1": {"class_type": "KSampler", "inputs": {"steps": ["2", 0], "latent_image": ["3", 0]}}, "2": {"inputs": {"value": 7}}, "2": {"inputs": {"value": 8}}}"#;
        assert_eq!(of(&[("prompt", twice)]).get("Steps"), Some("7"));
        let many: Vec<String> = (0..5000).map(|i| format!("name {i}: {i}")).collect();
        assert_eq!(of(&[("parameters", &format!("a cat\nSteps: 20, {}", many.join(", ")))]).others.len(), MOST - 1);
        // One with very many words, that very many others want something from.
        let wide: String = (0..COUNT * 5).map(|i| format!(r#""text{i}": "word {i}", "#)).collect();
        let others: String = (0..COUNT).map(|i| format!(r#""{i}": {{"inputs": {{"guidance": ["wide", 0]}}}}, "#)).collect();
        let painter = r#""p": {"class_type": "KSampler", "inputs": {"steps": 4, "positive": ["wide", 0], "latent_image": ["0", 0]}}"#;
        let recipe = of(&[("prompt", &format!(r#"{{{others}"wide": {{"inputs": {{{wide}"b": 1}}}}, {painter}}}"#))]);
        assert_eq!((recipe.prompt.lines().count(), recipe.get("Steps"), recipe.get("Guidance")), (MOST_WORDS, Some("4"), None));
        // Many that take their weight from the same long text, and a long name that leads to itself.
        let long = "ab ".repeat(100_000);
        let loras: String = (0..COUNT).map(|i| format!(r#""{i}": {{"inputs": {{"lora_name": "n{i}", "strength_model": ["long", 0], "model": ["{}", 0]}}}}, "#, i + 1)).collect();
        let painter = r#""p": {"class_type": "KSampler", "inputs": {"steps": 4, "seed": ["long", 0], "model": ["0", 0], "latent_image": ["0", 0]}}"#;
        let recipe = of(&[("prompt", &format!(r#"{{{loras}"long": {{"inputs": {{"value": "{long}"}}}}, {painter}}}"#))]);
        assert_eq!((recipe.get("LoRA").unwrap().split(", ").last(), recipe.get("Seed"), recipe.text.len() < 2000), (Some("n0"), None, true), "{}", recipe.text.len());
        let recipe = of(&[("prompt", &format!(r#"{{"0": {{"inputs": {{"lora_name": "{long}", "model": ["0", 0]}}}}, {painter}}}"#))]);
        assert_eq!(recipe.get("LoRA"), Some(long.as_str()));
        // Somebody has a chunk for each of the settings, and in some of them whole books.
        let books = "ab ".repeat(LONGEST / 6);
        let chunks = |count: usize| texts(&[&[("prompt", "a cat"), ("seed", "5"), ("steps", "4"), ("width", "5"), ("height", "5")][..], &vec![("book", books.as_str()); count]].concat());
        assert_eq!([0, 1, 3].map(|count| read(&chunks(count), None).map(|recipe| recipe.others.len())), [Some(0), Some(1), None]);
    }

    #[test]
    fn others_write_a_map() {
        let swarm = of(&[("parameters", r#"{"sui_image_params": {"prompt": "a cat", "negativeprompt": "dog", "model": "OfficialStableDiffusion/sd_xl_base", "seed": 7, "steps": 20, "cfgscale": 7.0,
            "aspectratio": "1:1", "width": 1024, "height": 768, "loras": ["a"], "loraweights": ["0.8"], "swarm_version": "0.9.6"}, "sui_extra_data": {"date": "2026"}}"#)]);
        assert_eq!((swarm.tool.as_str(), swarm.prompt.as_str(), swarm.negative.as_str()), ("SwarmUI", "a cat", "dog"));
        assert_eq!(settings(&swarm), [("Model", "sd_xl_base"), ("LoRA", "a"), ("Steps", "20"), ("CFG scale", "7"), ("Seed", "7"), ("Size", "1024x768")]);
        assert_eq!(swarm.others.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["aspectratio", "loraweights", "swarm_version"]);
        assert_eq!(swarm.text, "a cat\nNegative prompt: dog\nSteps: 20, Model: sd_xl_base, LoRA: a, CFG scale: 7, Seed: 7, Size: 1024x768, aspectratio: \"1:1\", loraweights: 0.8, swarm_version: 0.9.6");

        let fooocus = of(&[("parameters", r#"{"prompt": "a cat", "negative_prompt": "", "full_prompt": ["a cat", "sharp"], "styles": "['V2']", "performance": "Speed", "steps": 30,
            "resolution": "(1152, 896)", "guidance_scale": 4.0, "base_model": "juggernaut", "base_model_hash": "aeb7e9e689", "sampler": "dpmpp_2m_sde_gpu", "scheduler": "karras", "seed": "123"}"#)]);
        assert_eq!((fooocus.tool.as_str(), fooocus.get("Size"), fooocus.get("Model"), fooocus.get("CFG scale")), ("Fooocus", Some("1152x896"), Some("juggernaut"), Some("4")));
        assert!(fooocus.others.contains(&("full_prompt".to_string(), "a cat, sharp".to_string())));
        assert!(fooocus.text.contains(", full_prompt: \"a cat, sharp\"") && fooocus.text.contains(", styles: ['V2']"), "{}", fooocus.text);

        let invoke = of(&[("invokeai_metadata", r#"{"positive_prompt": "a cat", "negative_prompt": "dog", "width": 512, "height": 768, "seed": 9, "cfg_scale": 7.5, "steps": 50, "scheduler": "euler_a",
            "model": {"key": "x", "hash": "blake3:1", "name": "Dreamshaper 8", "base": "sd-1"}, "loras": [{"model": {"name": "ink"}, "weight": 0.75}]}"#)]);
        assert_eq!(settings(&invoke), [("Model", "Dreamshaper 8"), ("Model hash", "blake3:1"), ("LoRA", "ink:0.75"), ("Schedule type", "euler_a"), ("Steps", "50"), ("CFG scale", "7.5"), ("Seed", "9"), ("Size", "512x768")]);
        let old = of(&[("sd-metadata", r#"{"model_weights": "sd-1.5", "model_hash": "cc", "image": {"prompt": [{"prompt": "a cat", "weight": 1.0}], "steps": 50, "cfg_scale": 7.5, "width": 512, "height": 512, "seed": 3, "sampler": "k_lms"}}"#)]);
        assert_eq!((old.prompt.as_str(), old.get("Model"), old.get("Seed"), old.get("Size")), ("a cat", Some("sd-1.5"), Some("3"), Some("512x512")));
        let oldest = of(&[("Dream", r#""a cat, on a mat" -s 50 -S 4294967295 -W 512 -H 704 -C 7.5 -A k_lms"#)]);
        assert_eq!((oldest.prompt.as_str(), oldest.get("Seed"), oldest.get("Size"), oldest.get("Sampler")), ("a cat, on a mat", Some("4294967295"), Some("512x704"), Some("k_lms")));

        let novel = of(&[
            ("Title", "NovelAI generated image"),
            ("Software", "NovelAI"),
            ("Source", "NovelAI Diffusion V4.5 4BDE2A90"),
            ("Comment", r#"{"prompt": "1girl", "steps": 28, "height": 1216, "width": 832, "scale": 5.0, "seed": 11, "sampler": "k_euler_ancestral", "noise_schedule": "karras",
                "v4_prompt": {"caption": {"base_caption": "1girl", "char_captions": [{"char_caption": "girl, red hair", "centers": [{"x": 0.5, "y": 0.5}]}]}}, "uc": "lowres"}"#),
        ]);
        assert_eq!((novel.prompt.as_str(), novel.negative.as_str()), ("1girl\n| 1: girl, red hair", "lowres"));
        assert_eq!(settings(&novel), [("Model", "NovelAI Diffusion V4.5 4BDE2A90"), ("Sampler", "k_euler_ancestral"), ("Schedule type", "karras"), ("Steps", "28"), ("CFG scale", "5"), ("Seed", "11"), ("Size", "832x1216")]);

        let easy = of(&[("prompt", "a cat"), ("negative_prompt", "dog"), ("seed", "5"), ("num_inference_steps", "25"), ("guidance_scale", "7.5"), ("width", "512"), ("height", "512"), ("use_stable_diffusion_model", "sd-v1-5")]);
        assert_eq!((easy.tool.as_str(), easy.negative.as_str(), easy.get("Steps"), easy.get("Model")), ("Easy Diffusion", "dog", Some("25"), Some("sd-v1-5")));
        [swarm, fooocus, invoke, old, oldest, novel, easy].iter().for_each(check_copy);
        let midjourney = of(&[("Author", "somebody"), ("Description", "a cat on a mat --ar 16:9 --v 6.1 Job ID: 0123-4567")]);
        assert_eq!((midjourney.tool.as_str(), midjourney.prompt.as_str()), ("Midjourney", "a cat on a mat --ar 16:9 --v 6.1"));
        // Chunks that say something else.
        assert_eq!(read(&texts(&[("Software", "Paint"), ("Comment", "{\"a\": 1}"), ("Description", "a photo"), ("prompt", "nothing")]), None), None);
    }

    #[test]
    fn other_pictures_have_it_in_their_notes() {
        use crate::exif::tests::{ascii, unicode_comment, write};
        use crate::exif::{MAKE, MODEL};
        let read_notes = |lists| read(&[], Some(&Exif::read(&write(false, lists)).unwrap()));
        let webui = read_notes([vec![], vec![unicode_comment(WEBUI, false)], vec![]]).unwrap();
        assert_eq!((webui.get("Seed"), webui.text.as_str()), (Some("1234567890123"), WEBUI));
        let comfy = read_notes([vec![ascii(MAKE, "workflow:{\"nodes\": []}"), ascii(MODEL, &format!("Prompt: {COMFY}"))], vec![], vec![]]).unwrap();
        assert_eq!((comfy.tool.as_str(), comfy.get("Steps")), ("ComfyUI", Some("30")));
        let both = format!("{{\"prompt\": {COMFY}, \"workflow\": {{}}}}");
        assert_eq!(read_notes([vec![], vec![unicode_comment(&both, true)], vec![]]).unwrap().get("Steps"), Some("30"));
        // What people write themselves.
        for comment in ["a nice day", "Seed: my garden", "{\"a\": 1}"] {
            assert_eq!(read_notes([vec![ascii(MAKE, "Canon")], vec![unicode_comment(comment, true)], vec![]]), None, "{comment}");
        }
    }

    #[test]
    fn odd_texts_do_no_harm() {
        for text in ["Steps:", ": , :", "Steps: \"", "Steps: 1, \"", "Steps: [", "a: 1, b: \\", "Negative prompt:", "Negative prompt:\nNegative prompt:", "Steps: 도, 봉: 산, 셋: \"넷", "Steps: 1,,,,"] {
            let _ = (webui(text), pairs(text), dream(text));
        }
        for at in 0..COMFY.len() {
            if let Some(cut) = COMFY.get(..at) {
                assert_eq!(read(&texts(&[("prompt", cut)]), None), None);
            }
        }
        for line in ["\"", "\" -s", "-s", "a -s -S -W", "\"a\" -s50 -S1 -W1 -H2 -C"] {
            let _ = dream(line);
        }
        assert_eq!(dream("\"a\" -s50 -S1 -W1 -H2 -C").get("Size"), Some("1x2"));
    }
}
