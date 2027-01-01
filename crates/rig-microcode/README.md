# rig-microcode

Lets a model speak in statements of eight bytes, through [Rig](https://github.com/0xPlaygrounds/rig).

A statement is a head of up to four bytes and the numbers of one or two earlier
thoughts: `causes.causal.insight[3,7]`. Two bytes can mean any of 65,535 thoughts,
however long they are, and a statement is a thought itself.

```rust,ignore
let talk = Talk::default();
talk.note(["it rained", "the street is wet"])?;
let agent = AgentBuilder::new(model)
    .tools([talk.note_tool(), talk.look_up_tool(), talk.say_tool("relate", "How thoughts relate.", graph.clone())])
    .max_turns(8)
    .build();
agent.prompt(format!("Relate these.\n{}", talk.show())).await?;
let bytes = graph.pack(&said); // the codebook's mark, then eight bytes each
```

`examples/graph.rs` lets a model sort a conversation into episodes and say what
caused what.

## Why the model doesn't see the bytes

A model doesn't pay by the byte. 200 random statements with a verb, a tense, a
feeling, a kind of reasoning and two numbers up to 65,535:

| Written as | Tokens per statement |
|---|---|
| a sentence | 46.6 |
| JSON | 48.6 |
| words, `tell.feel.past.grief.cause[1,2]` | 23.6 |
| numbers, `0.13.11.10[1,2]` | 15.0 |
| base64 | 11.7 |
| hex | 10.1 |

Cheap to send is not cheap to read. A small model, 80 statements each, with the
whole codebook in its instructions and numbers up to 999:

| | Read right | Tokens it needed per statement | Written right |
|---|---|---|---|
| words | 95 % | 66 | |
| numbers | 99 % | 106 | 100 % |
| hex | 94 % | 138 | 75 % |
| base64 | 59 % | 460 | 86 % |

Output is dearer than input, so base64 costs more than the sentence it replaces.
Some of the missing percent are refusals: a page of codes looks like
code-breaking to a safety filter, and a larger model
refused nearly every one.
The same model filled in named fields without a refusal.

So the model gets named fields and reads words, and everybody else gets bytes.

Once measured, with one codebook and random statements. It is a reason for this
shape, not a benchmark.

## Things to know

* The crate knows no words. A codebook is JSON: four lists of fields, one for each
  byte of the head. Fields that share a byte are multiplied, up to 256.
* Both sides need the same codebook. `Codebook::mark` is the same only for the same
  words in the same order, packed statements start with it, and others are refused.
* A thought is never changed, so its number keeps its meaning. `take_out` removes
  thoughts together with every statement that rests on them, and their numbers stay
  empty.
* `Talk::going_on` opens a talk with the thoughts of an earlier one, and `after` gives
  what is new since then. Where they are kept in between is up to the caller, who also
  has to keep the mark of the codebook with each statement, and the last number if its
  thought was taken out.
* The same statement again is the same thought. How often something was said has to be
  counted elsewhere.
* What a model says is a claim. That it says `causal` proves nothing.
* A thought can be an address the model knows by heart. Asked for 60 random verses of
  the King James Bible by address alone, a large model gave 59 word for word.
