use rig_microcode::{Codebook, Statement};
use serde_json::{Value, json};

fn book(json: Value) -> Result<Codebook, serde_json::Error> {
    serde_json::from_value(json)
}

fn small() -> Value {
    json!([
        [{ "name": "say", "words": ["tell", "ask"] }],
        [{ "name": "verb", "words": ["feel", "think", "hold"] }, { "name": "tense", "words": ["past", "present"] }],
        [{ "name": "quale", "words": ["trust", "grief"] }],
        [],
    ])
}

#[test]
fn a_statement_is_eight_bytes_and_reads_as_words() {
    let book = book(small()).unwrap();
    let said = book.parse("ask.hold.past.grief[258,3]").unwrap();
    // hold is 2, past is 0: 2 * 2 + 0. The numbers start with their low byte.
    assert_eq!(said.to_bytes(), [1, 4, 1, 0, 2, 1, 3, 0]);
    assert_eq!(Statement::from_bytes(said.to_bytes()), said);
    assert_eq!(book.read(said).unwrap(), "ask.hold.past.grief[258,3]");
    assert_eq!(
        book.read(book.parse("tell.feel.past.trust[7]").unwrap())
            .unwrap(),
        "tell.feel.past.trust[7]"
    );
}

#[test]
fn every_head_there_is_reads_and_parses_back() {
    let book = book(small()).unwrap();
    let mut heads = 0;
    for h0 in 0..=255 {
        for h1 in 0..=255 {
            for h2 in 0..4 {
                let said = Statement {
                    head: [h0, h1, h2, 0],
                    a: 1,
                    b: 65535,
                };
                if let Ok(words) = book.read(said) {
                    heads += 1;
                    assert_eq!(book.parse(&words).unwrap(), said);
                }
            }
        }
    }
    assert_eq!(heads, 2 * (3 * 2) * 2);
}

#[test]
fn what_is_not_in_the_codebook_is_not_read() {
    let book = book(small()).unwrap();
    for head in [[2, 0, 0, 0], [0, 6, 0, 0], [0, 0, 2, 0], [0, 0, 0, 1]] {
        assert!(
            book.read(Statement { head, a: 1, b: 0 }).is_err(),
            "{head:?}"
        );
    }
    for text in [
        "ask.hold.past.joy[1,2]",
        "ask.hold.past[1,2]",
        "ask.hold.past.grief.x[1,2]",
        "ask.hold.past.grief",
        "ask.hold.past.grief[1,65536]",
    ] {
        assert!(book.parse(text).is_err(), "{text}");
    }
}

#[test]
fn only_a_side_with_the_same_codebook_can_unpack() {
    let mine = book(small()).unwrap();
    let said = [
        mine.parse("tell.feel.past.trust[1,2]").unwrap(),
        mine.parse("ask.think.present.grief[3]").unwrap(),
    ];
    let packed = mine.pack(&said);
    assert_eq!(packed.len(), 8 + 2 * 8);
    assert_eq!(book(small()).unwrap().unpack(&packed).unwrap(), said);

    let mut other = small();
    other[2][0]["words"] = json!(["grief", "trust"]);
    assert!(
        book(other).unwrap().unpack(&packed).is_err(),
        "the same words in another order mean something else"
    );

    assert!(mine.unpack(&packed[..packed.len() - 1]).is_err(), "cut off");
    let mut unknown = packed.clone();
    unknown[8] = 9;
    assert!(mine.unpack(&unknown).is_err(), "a head that is not in it");
}

#[test]
fn a_codebook_has_to_be_clear() {
    let words = |n: usize| (0..n).map(|i| format!("w{i}")).collect::<Vec<_>>();
    let one = |field: Value| book(json!([[field], [], [], []]));
    assert!(one(json!({ "name": "x", "words": words(256) })).is_ok());
    assert!(
        one(json!({ "name": "x", "words": words(257) })).is_err(),
        "more than a byte"
    );
    assert!(
        one(json!({ "name": "x", "words": [] })).is_err(),
        "nothing to say"
    );
    assert!(
        one(json!({ "name": "x", "words": ["w", "w"] })).is_err(),
        "twice"
    );
    assert!(
        one(json!({ "name": "x", "words": ["w.w"] })).is_err(),
        "could not be parsed"
    );
    assert!(
        one(json!({ "name": "a", "words": ["w"] })).is_err(),
        "is the first thought"
    );
    assert!(book(json!([[], [], [], []])).is_err(), "no field at all");
    let field = json!({ "name": "x", "words": ["w"] });
    assert!(
        book(json!([[field], [field], [], []])).is_err(),
        "two fields of the same name"
    );
}

#[test]
fn the_codebook_of_a_graph_is_one() {
    let graph: Codebook = serde_json::from_str(include_str!("../codebooks/graph.json")).unwrap();
    assert!(graph.parse("causes.causal.insight[1,2]").is_ok());
}
