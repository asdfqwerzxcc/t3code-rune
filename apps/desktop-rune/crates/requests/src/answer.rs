//! Where a set of questions stands: the page, what is picked or typed on each, and what to send.
//! Nothing here draws or talks to a server.

use std::borrow::Cow;
use std::collections::HashMap;

use rune::TextEdit;
use serde_json::{Map, Value};
use t3_store::{Id, Question, QuestionOption};

/// What the person has answered to one question so far.
#[derive(Clone, Default)]
pub struct Draft {
    /// Option values, in the order they were picked.
    selected: Vec<String>,
    pub text: TextEdit,
    pub keys: crate::pasted::Keys,
    /// Per-choice comments on a review card, by the option's answer value.
    pub notes: HashMap<String, TextEdit>,
    /// "None of these" was picked on a review card.
    pub none: bool,
}

impl Draft {
    fn new(question: &Question) -> Self {
        let text = question.initial_answer.clone().unwrap_or_default();
        Self { text: TextEdit::new(text), ..Self::default() }
    }

    pub fn has_text(&self) -> bool {
        !self.text.text.trim().is_empty()
    }
}

/// The value that answers with an option. An explicit provider value stays exact; a label-only
/// option uses its trimmed label everywhere (client, shim validator, timeline read model).
pub fn value(option: &QuestionOption) -> &str {
    option.value.as_deref().unwrap_or_else(|| option.label.trim())
}

pub fn takes_text(question: &Question) -> bool {
    question.allow_custom_answer != Some(false)
}

/// Provider values stay exact, spaces included. Only an option without one matches by its label.
fn offered(question: &Question, wanted: &str) -> Option<String> {
    if question.options.iter().any(|option| option.value.as_deref() == Some(wanted)) {
        return Some(wanted.to_owned());
    }
    let label = wanted.trim();
    let named = |option: &QuestionOption| option.value.is_none() && option.label.trim() == label;
    (!label.is_empty() && question.options.iter().any(named)).then(|| label.to_owned())
}

fn is_selected(question: &Question, draft: &Draft, option: &str) -> bool {
    // On a review card the typed text is a shared comment; it never clears the picks.
    if !question.is_review() && takes_text(question) && draft.has_text() {
        return false;
    }
    offered(question, option).is_some_and(|value| draft.selected.contains(&value))
}

/// A review card's answer: the version it was written against, what was picked (or `none`),
/// the per-choice comments and the shared comment.
fn review_answer(question: &Question, draft: &Draft) -> Option<Value> {
    let version = question.version.as_deref()?;
    let picked: Vec<String> = draft
        .selected
        .iter()
        .filter(|picked| {
            question.options.iter().any(|option| {
                option.pickable()
                    && offered(question, value(option)).as_deref() == Some(picked.as_str())
            })
        })
        .cloned()
        .collect();
    let allow_text = takes_text(question);
    let comment = if allow_text { draft.text.text.trim() } else { "" };
    let none = draft.none && picked.is_empty();
    // Only a picked choice carries its comment; an unpicked choice or None sends none, and a
    // card that disallows custom answers sends neither notes nor a shared comment.
    let notes: Map<String, Value> = if none || !allow_text {
        Map::new()
    } else {
        question
            .options
            .iter()
            .filter_map(|option| {
                let key = value(option);
                if !picked.iter().any(|pick| pick == key) {
                    return None;
                }
                let note = draft.notes.get(key)?.text.trim();
                (!note.is_empty()).then(|| (key.to_owned(), Value::from(note)))
            })
            .collect()
    };
    if picked.is_empty() && !none && comment.is_empty() && notes.is_empty() {
        return None;
    }
    let mut answer = Map::new();
    answer.insert("version".into(), Value::from(version));
    answer.insert("picked".into(), Value::from(picked));
    answer.insert("none".into(), Value::from(none));
    if !comment.is_empty() {
        answer.insert("comment".into(), Value::from(comment));
    }
    answer.insert("notes".into(), Value::Object(notes));
    Some(Value::Object(answer))
}

/// What to send for one question, or none while it is unanswered.
fn resolve(question: &Question, draft: &Draft) -> Option<Value> {
    if question.is_review() {
        return review_answer(question, draft);
    }
    // Text cannot stand in for a required number of checked options.
    let needs_picks = question.multi_select
        && question.required == Some(true)
        && question.min_selections.is_some();
    let typed = match &question.initial_answer {
        _ if !takes_text(question) => None,
        // A prefilled answer goes back exactly as it was left, even when emptied.
        Some(_) => Some(draft.text.text.as_str()),
        None => Some(draft.text.text.trim()).filter(|text| !text.is_empty()),
    };
    if let Some(typed) = typed.filter(|text| !text.is_empty() && !needs_picks) {
        return Some(typed.into());
    }
    if question.required == Some(false) && question.options.is_empty() {
        return Some("".into());
    }
    let picked = &draft.selected;
    if !question.multi_select {
        return picked.first().map(String::as_str).or(typed).map(Value::from);
    }
    if picked.is_empty() {
        // Checking nothing answers "none of these" unless the provider requires a choice.
        let none = || (question.required != Some(true)).then(|| Value::Array(Vec::new()));
        return if needs_picks { None } else { typed.map(Value::from).or_else(none) };
    }
    let enough = picked.len() >= question.min_selections.unwrap_or(1) as usize;
    enough.then(|| picked.clone().into())
}

/// What picking an option leads to.
#[derive(Debug, PartialEq)]
pub struct Picked {
    /// The page is answered by this alone, so it can move on by itself.
    pub settles: bool,
    /// Text the pick replaced, which should not be lost.
    pub set_aside: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// The page still needs an answer.
    Stay,
    Next,
    Submit(Map<String, Value>),
}

#[derive(Clone, Default)]
pub struct Asking {
    page: usize,
    /// The last move went to an earlier page.
    pub backwards: bool,
    pub collapsed: bool,
    /// Counts what the person did, so a move that was planned earlier can tell it is outdated.
    pub turn: u64,
    drafts: HashMap<Id, Draft>,
}

impl Asking {
    pub fn page(&self, questions: &[Question]) -> usize {
        self.page.min(questions.len().saturating_sub(1))
    }

    pub fn current<'a>(&self, questions: &'a [Question]) -> Option<&'a Question> {
        questions.get(self.page(questions))
    }

    pub fn is_last(&self, questions: &[Question]) -> bool {
        self.page(questions) + 1 >= questions.len()
    }

    pub fn draft(&self, question: &Question) -> Cow<'_, Draft> {
        match self.drafts.get(&question.id) {
            Some(draft) => Cow::Borrowed(draft),
            None => Cow::Owned(Draft::new(question)),
        }
    }

    pub fn paste(&mut self, question: &Question, text: &str) -> bool {
        let draft = self.draft_mut(question);
        let Some(rest) = draft.keys.intercept(text) else { return false };
        if !rest.is_empty() || !draft.text.selected().is_empty() {
            draft.text.insert(&rest);
        }
        self.typed(question);
        true
    }

    pub fn existing(&self, question: &Question) -> Option<&Draft> {
        self.drafts.get(&question.id)
    }

    pub fn draft_mut(&mut self, question: &Question) -> &mut Draft {
        self.drafts.entry(question.id.clone()).or_insert_with(|| Draft::new(question))
    }

    pub fn is_selected(&self, question: &Question, option: &QuestionOption) -> bool {
        is_selected(question, &self.draft(question), value(option))
    }

    /// Picks an option, or lets go of it where several may be picked.
    pub fn pick(&mut self, question: &Question, option: &QuestionOption) -> Option<Picked> {
        if !option.pickable() {
            return None;
        }
        let value = offered(question, value(option))?;
        self.turn += 1;
        let draft = self.draft_mut(question);
        if question.is_review() {
            draft.none = false;
            if !question.multi_select {
                draft.selected = vec![value.clone()];
                draft.notes.retain(|key, _| key == &value);
            } else if let Some(at) = draft.selected.iter().position(|it| *it == value) {
                draft.selected.remove(at);
                draft.notes.remove(&value);
            } else {
                draft.selected.push(value);
            }
            // A review card never submits on a click: the person may still add a per-choice
            // note or the shared comment before pressing Submit.
            return Some(Picked { settles: false, set_aside: None });
        }
        let untouched = question.initial_answer.as_deref() == Some(&draft.text.text);
        let set_aside = (draft.has_text() && !untouched).then(|| draft.text.text.trim().to_owned());
        draft.text = TextEdit::default();
        if !question.multi_select {
            draft.selected = vec![value];
        } else if let Some(at) = draft.selected.iter().position(|it| *it == value) {
            draft.selected.remove(at);
        } else {
            draft.selected.push(value);
        }
        Some(Picked { settles: !question.multi_select, set_aside })
    }

    /// Marks "none of these" on a review card. Picking an option takes it back.
    pub fn set_none(&mut self, question: &Question, none: bool) -> bool {
        if !question.is_review() {
            return false;
        }
        self.turn += 1;
        let draft = self.draft_mut(question);
        draft.none = none;
        if none {
            draft.selected.clear();
            draft.notes.clear();
        }
        true
    }

    pub fn is_none(&self, question: &Question) -> bool {
        self.draft(question).none
    }

    /// The comment on one choice, kept apart from the shared comment.
    pub fn note<'a>(&'a self, question: &Question, option: &QuestionOption) -> Cow<'a, TextEdit> {
        let key = value(option);
        match self.drafts.get(&question.id).and_then(|draft| draft.notes.get(key)) {
            Some(note) => Cow::Borrowed(note),
            None => Cow::Owned(TextEdit::default()),
        }
    }

    pub fn note_mut(&mut self, question: &Question, option: &QuestionOption) -> &mut TextEdit {
        let key = value(option).to_owned();
        self.draft_mut(question).notes.entry(key).or_default()
    }

    /// Call after each edit of the page's text. Typing lets go of the options, except on a review
    /// card where the text is a shared comment beside them.
    pub fn typed(&mut self, question: &Question) {
        self.turn += 1;
        if question.is_review() {
            return;
        }
        let draft = self.draft_mut(question);
        if question.initial_answer.is_some() || draft.has_text() {
            draft.selected.clear();
        }
    }

    pub fn answers(&self, questions: &[Question]) -> Option<Map<String, Value>> {
        let mut answers = Map::new();
        for question in questions {
            let draft = self.draft(question);
            if !draft.keys.is_empty() {
                return None;
            }
            match resolve(question, &draft) {
                Some(answer) => {
                    answers.insert(question.id.to_string(), answer);
                }
                None if question.required == Some(false) => {}
                None => return None,
            }
        }
        Some(answers)
    }

    pub fn can_advance(&self, questions: &[Question]) -> bool {
        match self.current(questions) {
            _ if self.is_last(questions) => self.answers(questions).is_some(),
            Some(question) => self.answers(std::slice::from_ref(question)).is_some(),
            None => false,
        }
    }

    pub fn advance(&mut self, questions: &[Question]) -> Step {
        if questions.is_empty() || !self.can_advance(questions) {
            return Step::Stay;
        }
        self.turn += 1;
        if self.is_last(questions) {
            return self.answers(questions).map_or(Step::Stay, Step::Submit);
        }
        self.page = self.page(questions) + 1;
        self.backwards = false;
        Step::Next
    }

    pub fn back(&mut self, questions: &[Question]) -> bool {
        let page = self.page(questions);
        if page == 0 {
            return false;
        }
        self.turn += 1;
        self.page = page - 1;
        self.backwards = true;
        true
    }

    /// The per-choice comments still unsent, for when a review card goes away without an answer.
    pub fn unsent_notes(&self, questions: &[Question]) -> Vec<String> {
        let mut texts = Vec::new();
        for question in questions {
            let Some(draft) = self.drafts.get(&question.id) else { continue };
            for option in &question.options {
                let note = takes_text(question)
                    .then(|| draft.notes.get(value(option)).map(|note| note.text.trim()))
                    .flatten()
                    .filter(|note| !note.is_empty());
                if let Some(note) = note {
                    texts.push(format!("{}: {note}", option.label));
                }
            }
        }
        texts
    }

    /// What was typed on any page, for when the questions go away without an answer.
    pub fn unsent_text(&self, questions: &[Question]) -> Option<String> {
        let typed = questions.iter().filter_map(|question| {
            let draft = self.drafts.get(&question.id)?;
            let untouched = question.initial_answer.as_deref() == Some(&draft.text.text);
            (draft.has_text() && !untouched).then(|| draft.text.text.trim())
        });
        let typed: Vec<&str> = typed.collect();
        (!typed.is_empty()).then(|| typed.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn question(id: &str, labels: &[&str]) -> Question {
        let option =
            |label: &&str| QuestionOption { label: label.to_string(), ..Default::default() };
        Question {
            id: id.into(),
            options: labels.iter().map(option).collect(),
            ..Question::default()
        }
    }

    fn write(asking: &mut Asking, question: &Question, text: &str) {
        asking.draft_mut(question).text = TextEdit::new(text);
        asking.typed(question);
    }

    fn sent(asking: &Asking, question: &Question) -> Option<Value> {
        asking.answers(std::slice::from_ref(question)).map(Value::Object)
    }

    #[test]
    fn one_choice_replaces_the_last_and_several_add_up() {
        let mut asking = Asking::default();
        let single = question("q", &["A", "B"]);
        assert_eq!(sent(&asking, &single), None);
        asking.pick(&single, &single.options[0]);
        assert!(asking.pick(&single, &single.options[1]).unwrap().settles);
        assert_eq!(sent(&asking, &single), Some(json!({ "q": "B" })));

        let several = Question { multi_select: true, ..question("m", &["A", "B", "C"]) };
        assert_eq!(sent(&asking, &several), Some(json!({ "m": [] })));
        for option in [2, 0, 1, 0] {
            assert!(!asking.pick(&several, &several.options[option]).unwrap().settles);
        }
        assert_eq!(sent(&asking, &several), Some(json!({ "m": ["C", "B"] })));
    }

    #[test]
    fn a_pasted_key_never_becomes_an_answer() {
        let mut asking = Asking::default();
        let q = Question { required: Some(false), ..question("q", &[]) };
        let pasted = format!("use this\nghp_{}", "aB3dEF".repeat(6));
        assert!(asking.paste(&q, &pasted));
        assert_eq!(asking.draft(&q).text.text.as_str(), "use this\n");
        assert_eq!(sent(&asking, &q), None);
    }

    #[test]
    fn text_and_options_take_each_others_place() {
        let mut asking = Asking::default();
        let q = question("q", &["A"]);
        asking.pick(&q, &q.options[0]);
        write(&mut asking, &q, "  ");
        assert!(asking.is_selected(&q, &q.options[0]), "blank text is no answer");
        write(&mut asking, &q, " neither ");
        assert!(!asking.is_selected(&q, &q.options[0]));
        assert_eq!(sent(&asking, &q), Some(json!({ "q": "neither" })));
        let picked = asking.pick(&q, &q.options[0]).unwrap();
        assert_eq!(picked.set_aside.as_deref(), Some("neither"));
        assert_eq!(sent(&asking, &q), Some(json!({ "q": "A" })));
    }

    #[test]
    fn a_required_number_of_choices_cannot_be_typed_away() {
        let mut asking = Asking::default();
        let q = Question {
            multi_select: true,
            required: Some(true),
            min_selections: Some(2),
            ..question("q", &["A", "B"])
        };
        write(&mut asking, &q, "both");
        assert_eq!(sent(&asking, &q), None);
        asking.pick(&q, &q.options[0]);
        assert_eq!(sent(&asking, &q), None);
        asking.pick(&q, &q.options[1]);
        assert_eq!(sent(&asking, &q), Some(json!({ "q": ["A", "B"] })));
    }

    #[test]
    fn values_go_out_exactly_and_optional_questions_can_be_skipped() {
        let mut asking = Asking::default();
        let mut q = question("q", &["Same", "Same"]);
        q.options[1].value = Some(" same ".into());
        asking.pick(&q, &q.options[1]);
        assert!(!asking.is_selected(&q, &q.options[0]));
        assert_eq!(sent(&asking, &q), Some(json!({ "q": " same " })));

        let skipped = Question { required: Some(false), ..question("s", &["A"]) };
        assert_eq!(sent(&asking, &skipped), Some(json!({})));
        let blank = Question { required: Some(false), ..question("b", &[]) };
        assert_eq!(sent(&asking, &blank), Some(json!({ "b": "" })));
    }

    #[test]
    fn a_prefilled_answer_counts_until_it_is_changed() {
        let mut asking = Asking::default();
        let q = Question { initial_answer: Some("main ".into()), ..question("q", &["dev"]) };
        assert_eq!(sent(&asking, &q), Some(json!({ "q": "main " })));
        assert_eq!(asking.pick(&q, &q.options[0]).unwrap().set_aside, None);
        assert_eq!(sent(&asking, &q), Some(json!({ "q": "dev" })));
        write(&mut asking, &q, "");
        assert_eq!(sent(&asking, &q), Some(json!({ "q": "" })));
    }

    #[test]
    fn pages_wait_for_an_answer_and_remember_it() {
        let questions = [question("a", &["1", "2"]), question("b", &[])];
        let mut asking = Asking::default();
        assert_eq!(asking.advance(&questions), Step::Stay);
        assert!(!asking.back(&questions));

        asking.pick(&questions[0], &questions[0].options[1]);
        assert_eq!(asking.advance(&questions), Step::Next);
        assert!(!asking.backwards);
        assert_eq!(asking.advance(&questions), Step::Stay);

        write(&mut asking, &questions[1], "later");
        assert!(asking.back(&questions));
        assert!(asking.backwards);
        assert!(asking.is_selected(&questions[0], &questions[0].options[1]));
        assert_eq!(asking.unsent_text(&questions).as_deref(), Some("later"));

        assert_eq!(asking.advance(&questions), Step::Next);
        let Step::Submit(answers) = asking.advance(&questions) else { panic!("not submitted") };
        assert_eq!(Value::Object(answers), json!({ "a": "2", "b": "later" }));
    }

    #[test]
    fn anything_done_since_outdates_a_planned_move() {
        let questions = [question("a", &["1", "2"]), question("b", &["3"])];
        let mut asking = Asking::default();
        let mut last = asking.turn;
        let mut moved = |asking: &Asking| std::mem::replace(&mut last, asking.turn) != asking.turn;
        asking.pick(&questions[0], &questions[0].options[0]);
        assert!(moved(&asking));
        asking.pick(&questions[0], &questions[0].options[0]);
        assert!(moved(&asking));
        asking.advance(&questions);
        assert!(moved(&asking));
        asking.back(&questions);
        assert!(moved(&asking));
        write(&mut asking, &questions[0], "x");
        assert!(moved(&asking));
    }

    fn review(id: &str, version: &str, labels: &[&str]) -> Question {
        Question {
            id: id.into(),
            version: Some(version.into()),
            multi_select: true,
            ..question(id, labels)
        }
    }

    #[test]
    fn a_review_card_keeps_picks_and_its_shared_comment() {
        let mut asking = Asking::default();
        let q = review("design", "v2", &["A", "B"]);
        asking.pick(&q, &q.options[0]);
        write(&mut asking, &q, "B is calmer, A is faster");
        assert!(asking.is_selected(&q, &q.options[0]), "the comment does not clear the pick");
        assert_eq!(
            sent(&asking, &q),
            Some(json!({ "design": {
                "version": "v2", "picked": ["A"], "none": false,
                "comment": "B is calmer, A is faster", "notes": {}
            } }))
        );
    }

    #[test]
    fn a_reference_choice_is_read_only_on_a_review_card() {
        let mut asking = Asking::default();
        let mut q = review("design", "v2", &["A", "Reference"]);
        q.options[1].reference = Some(true);
        assert!(asking.pick(&q, &q.options[1]).is_none());
        assert_eq!(sent(&asking, &q), None, "nothing is answered by a reference");
    }

    #[test]
    fn a_review_answer_carries_version_none_and_per_choice_notes() {
        let mut asking = Asking::default();
        let q = review("design", "v3", &["A", "B"]);
        asking.pick(&q, &q.options[1]);
        asking.draft_mut(&q).notes.insert("B".into(), TextEdit::new("  Use this spacing "));
        asking.draft_mut(&q).notes.insert("A".into(), TextEdit::new("   "));
        assert_eq!(
            sent(&asking, &q),
            Some(json!({ "design": {
                "version": "v3", "picked": ["B"], "none": false,
                "notes": { "B": "Use this spacing" }
            } }))
        );

        let mut none = Asking::default();
        assert!(none.set_none(&q, true));
        assert_eq!(
            sent(&none, &q),
            Some(json!({ "design": {
                "version": "v3", "picked": [], "none": true, "notes": {}
            } }))
        );
    }

    #[test]
    fn notes_for_unpicked_choices_or_after_none_are_not_sent() {
        let mut asking = Asking::default();
        let q = review("design", "v2", &["A", "B"]);
        asking.pick(&q, &q.options[0]);
        asking.draft_mut(&q).notes.insert("A".into(), TextEdit::new("Keep A"));
        asking.draft_mut(&q).notes.insert("B".into(), TextEdit::new("B was never picked"));
        assert_eq!(
            sent(&asking, &q),
            Some(json!({ "design": {
                "version": "v2", "picked": ["A"], "none": false,
                "notes": { "A": "Keep A" }
            } })),
            "a note on an unpicked option is not submitted"
        );

        // Unpicking A drops its note as well; the draft no longer has an answer.
        asking.pick(&q, &q.options[0]);
        assert!(!asking.draft(&q).notes.contains_key("A"), "unpicking clears the choice's note");
        assert_eq!(sent(&asking, &q), None);

        // Picking and writing a note, then choosing None of these, sends no note.
        asking.pick(&q, &q.options[0]);
        asking.draft_mut(&q).notes.insert("A".into(), TextEdit::new("Keep A"));
        assert!(asking.set_none(&q, true));
        assert!(asking.draft(&q).notes.is_empty(), "none clears per-choice notes");
        assert_eq!(
            sent(&asking, &q),
            Some(json!({ "design": {
                "version": "v2", "picked": [], "none": true, "notes": {}
            } }))
        );

        // A single-select card switching choices sends only the new choice's note.
        let mut single = review("design", "v2", &["A", "B"]);
        single.multi_select = false;
        let mut asking = Asking::default();
        asking.pick(&single, &single.options[0]);
        asking.draft_mut(&single).notes.insert("A".into(), TextEdit::new("Old choice"));
        asking.pick(&single, &single.options[1]);
        asking.draft_mut(&single).notes.insert("B".into(), TextEdit::new("New choice"));
        assert_eq!(
            sent(&asking, &single),
            Some(json!({ "design": {
                "version": "v2", "picked": ["B"], "none": false,
                "notes": { "B": "New choice" }
            } }))
        );
    }

    #[test]
    fn a_review_card_with_custom_answers_disabled_sends_no_comment_or_notes() {
        let mut asking = Asking::default();
        let q =
            Question { allow_custom_answer: Some(false), ..review("design", "v2", &["A", "B"]) };
        asking.pick(&q, &q.options[0]);
        write(&mut asking, &q, "not allowed");
        asking.draft_mut(&q).notes.insert("A".into(), TextEdit::new("not allowed either"));
        assert_eq!(
            sent(&asking, &q),
            Some(json!({ "design": {
                "version": "v2", "picked": ["A"], "none": false, "notes": {}
            } })),
            "allow_custom_answer:false drops the shared comment and per-choice notes"
        );
        assert!(asking.unsent_notes(std::slice::from_ref(&q)).is_empty());
    }

    #[test]
    fn a_padded_label_only_option_uses_its_trimmed_value_everywhere() {
        let mut asking = Asking::default();
        let mut q = review("design", "v2", &["placeholder"]);
        q.options = vec![QuestionOption { label: " A ".into(), ..Default::default() }];
        assert_eq!(value(&q.options[0]), "A");
        asking.pick(&q, &q.options[0]).unwrap();
        assert!(asking.is_selected(&q, &q.options[0]));
        asking.draft_mut(&q).notes.insert("A".into(), TextEdit::new("trimmed note"));
        assert_eq!(
            sent(&asking, &q),
            Some(json!({ "design": {
                "version": "v2", "picked": ["A"], "none": false,
                "notes": { "A": "trimmed note" }
            } }))
        );
    }

    #[test]
    fn a_single_select_review_choice_waits_for_submit() {
        let mut asking = Asking::default();
        let mut q = review("design", "v2", &["A", "B"]);
        q.multi_select = false;
        let picked = asking.pick(&q, &q.options[0]).unwrap();
        assert!(!picked.settles, "clicking a review option never auto-submits");
        assert!(asking.is_selected(&q, &q.options[0]));
    }

    #[test]
    fn an_unanswered_review_card_cannot_be_submitted() {
        let asking = Asking::default();
        let q = review("design", "v2", &["A", "B"]);
        assert_eq!(sent(&asking, &q), None);
        assert!(!asking.can_advance(std::slice::from_ref(&q)));
    }

    #[test]
    fn per_choice_comments_survive_a_card_that_goes_away() {
        let mut asking = Asking::default();
        let q = review("design", "v2", &["A. Auto", "B. One picker"]);
        asking.note_mut(&q, &q.options[1]).text = "  Keep one button  ".to_owned();
        assert_eq!(
            asking.unsent_notes(std::slice::from_ref(&q)),
            ["B. One picker: Keep one button"]
        );
        asking.pick(&q, &q.options[1]);
        asking.set_none(&q, true);
        assert!(asking.is_selected(&q, &q.options[1]) == false, "none takes the pick back");
        assert!(asking.is_none(&q));
        asking.pick(&q, &q.options[0]);
        assert!(!asking.is_none(&q), "picking takes none back");
    }
}
