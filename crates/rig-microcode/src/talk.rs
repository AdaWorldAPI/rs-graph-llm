use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
};

use rig::{
    message::ToolName,
    tool::{DynamicTool, ToolErrorKind, ToolExecutionError, ToolOutput},
};
use serde_json::{Value, json};

use crate::{Codebook, Statement, Wrong};

/// Two bytes number them, and 0 means none.
pub const MOST_THOUGHTS: usize = u16::MAX as usize;

/// How many thoughts can be looked up at once.
const AT_ONCE: usize = 100;

/// Something that can be spoken about.
#[derive(Debug, Clone)]
pub enum Thought {
    Text(String),
    Said(Arc<Codebook>, Statement),
}

#[derive(Default)]
struct Thoughts {
    all: Vec<Thought>,
    /// The same statement again is the same thought.
    said: HashMap<([u8; 8], Statement), u16>,
}

impl Thoughts {
    fn room_for(&self, more: usize) -> Result<(), Wrong> {
        if more > MOST_THOUGHTS - self.all.len() {
            return Err(Wrong(format!(
                "a talk has room for {MOST_THOUGHTS} thoughts"
            )));
        }
        Ok(())
    }

    /// Asks for room first.
    fn add(&mut self, thought: Thought) -> u16 {
        self.all.push(thought);
        u16::try_from(self.all.len()).expect("there was room")
    }

    fn get(&self, number: u16) -> Option<&Thought> {
        self.all.get(usize::from(number).checked_sub(1)?)
    }

    fn line(&self, number: u16) -> Result<String, Wrong> {
        match self.get(number) {
            Some(Thought::Text(text)) => Ok(format!("{number} {text}")),
            Some(Thought::Said(codebook, statement)) => {
                Ok(format!("{number} {}", codebook.read(*statement)?))
            }
            None => Err(Wrong(format!(
                "there is no thought {number}, only 1 to {}",
                self.all.len()
            ))),
        }
    }
}

/// The numbered thoughts of one conversation. A clone is the same talk.
///
/// Nothing in it is ever changed or removed, so a number always means the same.
#[derive(Clone, Default)]
pub struct Talk(Arc<Mutex<Thoughts>>);

impl Talk {
    fn thoughts(&self) -> MutexGuard<'_, Thoughts> {
        self.0.lock().unwrap_or_else(|broken| broken.into_inner())
    }

    /// Keeps texts and gives them numbers: all of them or none.
    ///
    /// A text can be an address that the model knows by itself, such as `John 11:35`.
    pub fn note<T: Into<String>>(
        &self,
        texts: impl IntoIterator<Item = T>,
    ) -> Result<Vec<u16>, Wrong> {
        // One line each: a text must not look like further thoughts.
        let line = |text: T| text.into().split_whitespace().collect::<Vec<_>>().join(" ");
        let texts: Vec<_> = texts.into_iter().map(line).collect();
        if texts.iter().any(String::is_empty) {
            return Err(Wrong("a thought needs words".into()));
        }
        let mut thoughts = self.thoughts();
        thoughts.room_for(texts.len())?;
        Ok(texts
            .into_iter()
            .map(|t| thoughts.add(Thought::Text(t)))
            .collect())
    }

    /// Keeps statements and gives them numbers: all of them or none.
    ///
    /// They can only be about thoughts that were there before.
    pub fn say(
        &self,
        codebook: &Arc<Codebook>,
        statements: &[Statement],
    ) -> Result<Vec<u16>, Wrong> {
        let mut thoughts = self.thoughts();
        // The same statement again needs no room.
        let new: HashSet<_> = (statements.iter().map(|s| (codebook.mark(), *s)))
            .filter(|key| !thoughts.said.contains_key(key))
            .collect();
        thoughts.room_for(new.len())?;
        for (at, statement) in statements.iter().enumerate() {
            let known = |n: u16| thoughts.get(n).is_some();
            if !known(statement.a) || !(statement.b == 0 || known(statement.b)) {
                let is = codebook.read(*statement)?;
                let most = thoughts.all.len();
                return Err(Wrong(format!(
                    "statement {}, {is}, is about a thought that is not there; there are 1 to {most}",
                    at + 1
                )));
            }
            codebook.read(*statement)?;
        }
        let number = |statement: &Statement| {
            let key = (codebook.mark(), *statement);
            if let Some(number) = thoughts.said.get(&key) {
                return *number;
            }
            let number = thoughts.add(Thought::Said(codebook.clone(), *statement));
            thoughts.said.insert(key, number);
            number
        };
        Ok(statements.iter().map(number).collect())
    }

    /// A thought by its number, starting with 1.
    pub fn get(&self, number: u16) -> Option<Thought> {
        self.thoughts().get(number).cloned()
    }

    /// Everything that was said with this codebook, with its numbers.
    pub fn said(&self, codebook: &Codebook) -> Vec<(u16, Statement)> {
        let thoughts = self.thoughts();
        let said = thoughts
            .all
            .iter()
            .zip(1..)
            .filter_map(|(thought, number)| match thought {
                Thought::Said(with, statement) if with.mark() == codebook.mark() => {
                    Some((number, *statement))
                }
                _ => None,
            });
        said.collect()
    }

    /// All thoughts as a model reads them, one per line.
    pub fn show(&self) -> String {
        let thoughts = self.thoughts();
        let most = u16::try_from(thoughts.all.len()).expect("never more");
        let lines = (1..=most).map(|n| thoughts.line(n).expect("only what can be read was kept"));
        lines.collect::<Vec<_>>().join("\n")
    }

    /// Lets the model give numbers to things that have none yet.
    pub fn note_tool(&self) -> DynamicTool {
        let schema = json!({
            "type": "object",
            "properties": { "thoughts": { "type": "array", "items": { "type": "string" }, "description": "One short line each." } },
            "required": ["thoughts"],
            "additionalProperties": false,
        });
        tool(
            self,
            "note",
            "Keep new thoughts. Each gets a number, by which it can be spoken about.",
            schema,
            |talk, args| {
                let texts = list(args, "thoughts")?;
                let texts: Option<Vec<_>> = texts.iter().map(Value::as_str).collect();
                let texts = texts.ok_or_else(|| Wrong("a thought is a text".into()))?;
                Ok(json!({ "numbers": talk.note(texts)? }))
            },
        )
    }

    /// Lets the model read thoughts it has only the numbers of.
    pub fn look_up_tool(&self) -> DynamicTool {
        let schema = json!({
            "type": "object",
            "properties": { "numbers": { "type": "array", "items": { "type": "integer" } } },
            "required": ["numbers"],
            "additionalProperties": false,
        });
        tool(
            self,
            "look_up",
            &format!("Read thoughts by their numbers, up to {AT_ONCE} at once."),
            schema,
            |talk, args| {
                let numbers = list(args, "numbers")?;
                if numbers.len() > AT_ONCE {
                    return Err(Wrong(format!("only {AT_ONCE} at once")));
                }
                let thoughts = talk.thoughts();
                let line = |n: &Value| match n.as_u64().and_then(|n| u16::try_from(n).ok()) {
                    Some(n) => thoughts.line(n),
                    None => Err(Wrong(format!("{n} is not the number of a thought"))),
                };
                Ok(json!({ "thoughts": numbers.iter().map(line).collect::<Result<Vec<_>, _>>()? }))
            },
        )
    }

    /// Lets the model speak with this codebook. `about` tells it what for.
    ///
    /// A talk can have several of these, each with a name and a codebook of its own.
    pub fn say_tool(&self, name: &str, about: &str, codebook: Arc<Codebook>) -> DynamicTool {
        let schema = json!({
            "type": "object",
            "properties": { "statements": { "type": "array", "items": codebook.schema() } },
            "required": ["statements"],
            "additionalProperties": false,
        });
        let about = format!(
            "{about} Each statement is about one or two numbered thoughts and gets a number itself."
        );
        tool(self, name, &about, schema, move |talk, args| {
            let filled = list(args, "statements")?
                .iter()
                .enumerate()
                .map(|(at, given)| {
                    (codebook.filled(given))
                        .map_err(|Wrong(why)| Wrong(format!("statement {}: {why}", at + 1)))
                });
            let statements = filled.collect::<Result<Vec<_>, _>>()?;
            Ok(json!({ "numbers": talk.say(&codebook, &statements)? }))
        })
    }
}

fn list<'a>(args: &'a Value, name: &str) -> Result<&'a Vec<Value>, Wrong> {
    match args[name].as_array() {
        Some(list) if !list.is_empty() => Ok(list),
        _ => Err(Wrong(format!("{name} is a list with something in it"))),
    }
}

/// What is wrong goes back to the model, which can then do it better.
fn tool(
    talk: &Talk,
    name: &str,
    about: &str,
    schema: Value,
    does: impl Fn(&Talk, &Value) -> Result<Value, Wrong> + Send + Sync + 'static,
) -> DynamicTool {
    let talk = talk.clone();
    DynamicTool::new(
        ToolName::new(name).expect("the name of a tool"),
        about,
        schema,
        move |args| {
            let done = does(&talk, &args);
            Box::pin(async move {
                done.map(ToolOutput::json)
                    .map_err(|Wrong(why)| ToolExecutionError::new(ToolErrorKind::InvalidArgs, why))
            })
        },
    )
}
