use std::{collections::HashSet, fmt};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Why something is not a statement, or not a codebook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrong(pub(crate) String);

impl fmt::Display for Wrong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Wrong {}

fn wrong<T>(why: impl Into<String>) -> Result<T, Wrong> {
    Err(Wrong(why.into()))
}

/// One field that the model fills in, and the words it can choose from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Words {
    pub name: String,
    pub words: Vec<String>,
}

/// Four bytes that say what, and the numbers of the two thoughts it is about.
///
/// `b` is 0 if the statement is about one thought only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Statement {
    pub head: [u8; 4],
    pub a: u16,
    pub b: u16,
}

impl Statement {
    pub fn to_bytes(self) -> [u8; 8] {
        let [h0, h1, h2, h3] = self.head;
        let ([a0, a1], [b0, b1]) = (self.a.to_le_bytes(), self.b.to_le_bytes());
        [h0, h1, h2, h3, a0, a1, b0, b1]
    }

    pub fn from_bytes([h0, h1, h2, h3, a0, a1, b0, b1]: [u8; 8]) -> Self {
        Self {
            head: [h0, h1, h2, h3],
            a: u16::from_le_bytes([a0, a1]),
            b: u16::from_le_bytes([b0, b1]),
        }
    }
}

/// What the four bytes of a head mean.
///
/// Several fields can share a byte as long as all their combinations fit: twelve
/// verbs in twelve tenses are 144. A byte without fields is always 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "[Vec<Words>; 4]", into = "[Vec<Words>; 4]")]
pub struct Codebook {
    bytes: [Vec<Words>; 4],
    mark: [u8; 8],
}

impl From<Codebook> for [Vec<Words>; 4] {
    fn from(codebook: Codebook) -> Self {
        codebook.bytes
    }
}

impl TryFrom<[Vec<Words>; 4]> for Codebook {
    type Error = Wrong;

    fn try_from(bytes: [Vec<Words>; 4]) -> Result<Self, Wrong> {
        // The two that every statement has.
        let mut names = HashSet::from(["a", "b"]);
        let mut hash = Sha256::new();
        for fields in &bytes {
            let mut combinations = 1usize;
            for field in fields {
                if !is_word(&field.name) || !names.insert(&field.name) {
                    return wrong(format!("{:?} can't be the name of a field", field.name));
                }
                let mut seen = HashSet::new();
                if let Some(word) = (field.words.iter()).find(|w| !is_word(w) || !seen.insert(*w)) {
                    return wrong(format!("{word:?} can't be a word of {}", field.name));
                }
                combinations = combinations.saturating_mul(field.words.len());
                hash.update(&field.name);
                for word in &field.words {
                    hash.update(" ");
                    hash.update(word);
                }
                hash.update("\n");
            }
            if !(1..=256).contains(&combinations) {
                return wrong(format!("{combinations} combinations don't fit a byte"));
            }
            hash.update("\n");
        }
        if names.len() == 2 {
            return wrong("a codebook without a field");
        }
        let hash = hash.finalize();
        let mut mark = [0; 8];
        mark.copy_from_slice(&hash[..8]);
        Ok(Self { bytes, mark })
    }
}

/// Only these signs, so that a statement can be written down and read again.
fn is_word(word: &str) -> bool {
    let fine = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    !word.is_empty() && word.chars().all(fine)
}

impl Codebook {
    /// The same for the same fields and words in the same order, and only then.
    pub fn mark(&self) -> [u8; 8] {
        self.mark
    }

    fn fields(&self) -> impl Iterator<Item = &Words> {
        self.bytes.iter().flatten()
    }

    /// Makes a head of one word per field, in the order of the fields.
    fn head<'a>(
        &self,
        mut word: impl FnMut(&Words) -> Result<&'a str, Wrong>,
    ) -> Result<[u8; 4], Wrong> {
        let mut head = [0; 4];
        for (byte, fields) in head.iter_mut().zip(&self.bytes) {
            let mut code = 0;
            for field in fields {
                let word = word(field)?;
                let Some(at) = field.words.iter().position(|w| w == word) else {
                    return wrong(format!("{} can't be {word:?}", field.name));
                };
                code = code * field.words.len() + at;
            }
            *byte = u8::try_from(code).expect("the combinations fit a byte");
        }
        Ok(head)
    }

    /// The words of a head, in the order of the fields.
    fn words(&self, head: [u8; 4]) -> Result<Vec<&str>, Wrong> {
        let mut words = Vec::new();
        for (byte, fields) in head.into_iter().zip(&self.bytes) {
            let mut code = usize::from(byte);
            let start = words.len();
            for field in fields.iter().rev() {
                words.push(field.words[code % field.words.len()].as_str());
                code /= field.words.len();
            }
            if code != 0 {
                return wrong(format!("the codebook has no {byte} there"));
            }
            words[start..].reverse();
        }
        Ok(words)
    }

    /// `word.word[a,b]`, or `word.word[a]`.
    pub fn read(&self, statement: Statement) -> Result<String, Wrong> {
        let words = self.words(statement.head)?.join(".");
        Ok(match statement {
            Statement { a, b: 0, .. } => format!("{words}[{a}]"),
            Statement { a, b, .. } => format!("{words}[{a},{b}]"),
        })
    }

    /// The statement that [`read`](Self::read) writes like this.
    pub fn parse(&self, text: &str) -> Result<Statement, Wrong> {
        let shape = || Wrong(format!("{text:?} is not of the form word.word[a,b]"));
        let (head, about) =
            (text.strip_suffix(']').and_then(|t| t.split_once('['))).ok_or_else(shape)?;
        let mut given = head.split('.');
        let head = self.head(|_| given.next().ok_or_else(shape))?;
        let (a, b) = about.split_once(',').unwrap_or((about, "0"));
        match (a.parse(), b.parse(), given.next()) {
            (Ok(a), Ok(b), None) => Ok(Statement { head, a, b }),
            _ => Err(shape()),
        }
    }

    /// The fields of one statement, as a model is asked for them.
    pub(crate) fn schema(&self) -> Value {
        let number = |says: &str| json!({ "type": "integer", "description": says });
        let mut fields: Map<String, Value> = self
            .fields()
            .map(|field| {
                (
                    field.name.clone(),
                    json!({ "type": "string", "enum": field.words }),
                )
            })
            .collect();
        let mut needed: Vec<&str> = self.fields().map(|field| field.name.as_str()).collect();
        needed.push("a");
        fields.insert("a".into(), number("The number of the thought it is about."));
        fields.insert(
            "b".into(),
            number("The number of the second one, if there is one."),
        );
        json!({ "type": "object", "properties": fields, "required": needed, "additionalProperties": false })
    }

    /// One statement as a model filled it in.
    pub(crate) fn filled(&self, given: &Value) -> Result<Statement, Wrong> {
        let head = self.head(|field| match given[&field.name].as_str() {
            Some(word) => Ok(word),
            None => wrong(format!("{} is missing", field.name)),
        })?;
        let number = |name: &str| match &given[name] {
            Value::Null if name == "b" => Ok(0),
            value => match value.as_u64().and_then(|n| u16::try_from(n).ok()) {
                Some(number) => Ok(number),
                None => wrong(format!("{name} is not the number of a thought: {value}")),
            },
        };
        Ok(Statement {
            head,
            a: number("a")?,
            b: number("b")?,
        })
    }

    /// The mark, then eight bytes per statement.
    pub fn pack(&self, statements: &[Statement]) -> Vec<u8> {
        let mut bytes = self.mark.to_vec();
        bytes.extend(statements.iter().flat_map(|s| s.to_bytes()));
        bytes
    }

    /// Reads what [`pack`](Self::pack) wrote, if it was with the same codebook.
    pub fn unpack(&self, bytes: &[u8]) -> Result<Vec<Statement>, Wrong> {
        let Some(bytes) = bytes.strip_prefix(&self.mark) else {
            return wrong("that is another codebook");
        };
        let (eights, rest) = bytes.as_chunks();
        if !rest.is_empty() {
            return wrong("the last statement is cut off");
        }
        let statements: Vec<_> = eights.iter().map(|b| Statement::from_bytes(*b)).collect();
        for statement in &statements {
            self.words(statement.head)?;
        }
        Ok(statements)
    }
}
