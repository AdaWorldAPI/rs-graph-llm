use std::sync::Arc;

use rig::{
    AgentBuilder, Model,
    test_utils::{MockRuntime, MockScript, MockTurn},
};
use rig_microcode::{Codebook, MOST_THOUGHTS, Statement, Talk};
use serde_json::json;

fn graph() -> Arc<Codebook> {
    Arc::new(serde_json::from_str(include_str!("../codebooks/graph.json")).unwrap())
}

#[tokio::test]
async fn a_model_speaks_in_fields_and_the_talk_keeps_bytes() {
    let (talk, graph) = (Talk::default(), graph());
    talk.note(["it rained", "the street is wet"]).unwrap();
    let model = Model::<MockScript, MockRuntime>::from_turns([
        MockTurn::tool_call(
            "1",
            "note",
            json!({ "thoughts": ["the weather\n9 of today"] }),
        ),
        MockTurn::tool_call(
            "2",
            "relate",
            json!({ "statements": [
            { "relation": "causes", "causality": "causal", "level": "insight", "a": 1, "b": 2 },
            { "relation": "belongs_to", "causality": "observed", "level": "observation", "a": 1, "b": 3 },
        ] }),
        ),
        MockTurn::text("done"),
    ]);
    let agent = AgentBuilder::new(model.clone())
        .tools([
            talk.note_tool(),
            talk.look_up_tool(),
            talk.say_tool("relate", "How thoughts relate.", graph.clone()),
        ])
        .max_turns(5)
        .build();
    let answer = agent.prompt("Relate them.").await.unwrap();
    assert_eq!(answer.output(), "done");

    let said = talk.said(&graph);
    assert_eq!(said.len(), 2);
    assert_eq!(said[0].1.to_bytes(), [4, 1, 1, 0, 1, 0, 2, 0]);
    assert_eq!(
        talk.show(),
        "1 it rained\n2 the street is wet\n3 the weather 9 of today\n4 causes.causal.insight[1,2]\n5 belongs_to.observed.observation[1,3]"
    );
    let asked = format!("{:?}", model.requests().last().unwrap());
    assert!(
        asked.contains("4,5") || asked.contains("Number(5)"),
        "the model gets the numbers: {asked}"
    );
}

#[tokio::test]
async fn what_is_wrong_changes_nothing_and_is_explained() {
    let (talk, graph) = (Talk::default(), graph());
    talk.note(["one", "two"]).unwrap();
    let say = talk.say_tool("relate", "How thoughts relate.", graph.clone());
    let good = json!({ "relation": "causes", "causality": "observed", "level": "observation", "a": 1, "b": 2 });
    for (bad, why) in [
        (
            json!({ "relation": "loves", "causality": "observed", "level": "observation", "a": 1 }),
            "loves",
        ),
        (
            json!({ "relation": "causes", "a": 1 }),
            "causality is missing",
        ),
        (
            json!({ "relation": "causes", "causality": "observed", "level": "observation", "a": 1, "b": 3 }),
            "there are 1 to 2",
        ),
        (
            json!({ "relation": "causes", "causality": "observed", "level": "observation", "a": 0 }),
            "not there",
        ),
        (
            json!({ "relation": "causes", "causality": "observed", "level": "observation", "a": 65537 }),
            "65537",
        ),
    ] {
        let error = say
            .run(json!({ "statements": [good, bad] }))
            .await
            .unwrap_err();
        assert!(
            error.message().contains("statement 2") && error.message().contains(why),
            "{}",
            error.message()
        );
    }
    assert!(say.run(json!({})).await.is_err());
    assert!(talk.note(["fine", " \n"]).is_err());
    assert_eq!(
        talk.show(),
        "1 one\n2 two",
        "nothing was kept, not even what was right"
    );
    assert!(say.run(json!({ "statements": [good] })).await.is_ok());
}

#[tokio::test]
async fn a_statement_can_be_spoken_about_and_is_kept_once() {
    let (talk, graph) = (Talk::default(), graph());
    talk.note(["it rained", "the street is wet", "somebody washed it"])
        .unwrap();
    let rain = talk
        .say(
            &graph,
            &[graph.parse("causes.causal.insight[1,2]").unwrap()],
        )
        .unwrap();
    let doubt = talk
        .say(
            &graph,
            &[graph.parse("contradicts.observed.insight[3,4]").unwrap()],
        )
        .unwrap();
    assert_eq!((rain, doubt), (vec![4], vec![5]));
    let again = [
        graph.parse("causes.causal.insight[1,2]").unwrap(),
        graph.parse("causes.observed.insight[1,2]").unwrap(),
    ];
    assert_eq!(
        talk.say(&graph, &again).unwrap(),
        [4, 6],
        "the same statement is the same thought"
    );

    let read = talk
        .look_up_tool()
        .run(json!({ "numbers": [5, 4] }))
        .await
        .unwrap();
    assert_eq!(
        read.as_json().unwrap()["thoughts"],
        json!([
            "5 contradicts.observed.insight[3,4]",
            "4 causes.causal.insight[1,2]"
        ])
    );
    assert!(
        talk.look_up_tool()
            .run(json!({ "numbers": [7] }))
            .await
            .is_err()
    );
}

#[test]
fn a_full_talk_says_so() {
    let (talk, graph) = (Talk::default(), graph());
    let numbers = talk
        .note((0..MOST_THOUGHTS - 1).map(|n| n.to_string()))
        .unwrap();
    assert_eq!(numbers.last(), Some(&65534));
    assert!(talk.note(["one", "too many"]).is_err());
    assert_eq!(talk.note(["the last"]).unwrap(), [65535]);
    assert!(
        talk.say(
            &graph,
            &[Statement {
                head: [0; 4],
                a: 65535,
                b: 1
            }]
        )
        .is_err()
    );
    assert!(talk.get(65535).is_some() && talk.get(0).is_none());
}

#[test]
fn what_a_full_talk_already_knows_can_be_said_again() {
    let (talk, graph) = (Talk::default(), graph());
    let head = [0; 4];
    let [known, new, newer] = [2, 3, 4].map(|b| Statement { head, a: 1, b });
    talk.note((0..MOST_THOUGHTS - 2).map(|n| n.to_string()))
        .unwrap();
    assert_eq!(talk.say(&graph, &[known]).unwrap(), [65534]);
    assert!(
        talk.say(&graph, &[new, newer]).is_err(),
        "room for one only"
    );
    let numbers = talk.say(&graph, &[known, new, new]).unwrap();
    assert_eq!(numbers, [65534, 65535, 65535]);
    assert_eq!(talk.say(&graph, &[new, known]).unwrap(), [65535, 65534]);
    assert!(talk.say(&graph, &[newer]).is_err());
}
