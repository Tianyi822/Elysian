use super::{batch::reject, batch_execution::Failure, valid_request_id};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, HashSet},
    io,
};

pub(crate) const TOOL: &str = "request_user_input";
pub(crate) const MIXED: &str =
    "request_user_input 必须单独调用；本批所有工具均未执行，请分开重新提议";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InputQuestion {
    id: String,
    header: String,
    question: String,
    options: Vec<InputChoice>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    recommended_option_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InputChoice {
    id: String,
    label: String,
    description: String,
}

pub(crate) fn questions(raw: &str) -> Result<Vec<InputQuestion>, Failure> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        questions: Vec<InputQuestion>,
    }
    let invalid = |message| Failure::new("invalid-user-input", message);
    let shape = || invalid("请提供 1–3 个问题，每题包含 2–3 个不同选项");
    let input: Input = serde_json::from_str(raw).map_err(|_| shape())?;
    let limited = |s: &str, max| (1..=max).contains(&s.chars().count());
    if !(1..=3).contains(&input.questions.len())
        || input.questions.iter().any(|q| {
            !limited(&q.id, 64)
                || !limited(&q.header, 40)
                || !limited(&q.question, 1000)
                || q.recommended_option_id.chars().count() > 64
                || !(2..=3).contains(&q.options.len())
                || q.options.iter().any(|o| {
                    !limited(&o.id, 64) || !limited(&o.label, 100) || !limited(&o.description, 300)
                })
        })
    {
        return Err(shape());
    }
    let mut ids = HashSet::new();
    for q in &input.questions {
        if !valid_request_id(&q.id)
            || !ids.insert(&q.id)
            || q.header.trim().is_empty()
            || q.question.trim().is_empty()
        {
            return Err(invalid("问题编号必须唯一，标题和问题不能为空"));
        }
        let mut choices = HashSet::new();
        for o in &q.options {
            if !valid_request_id(&o.id)
                || !choices.insert(&o.id)
                || o.label.trim().is_empty()
                || o.description.trim().is_empty()
            {
                return Err(invalid("选项编号必须唯一，名称和解释不能为空"));
            }
        }
        if !q.recommended_option_id.is_empty() && !choices.contains(&q.recommended_option_id) {
            return Err(invalid("推荐项必须属于问题的选项"));
        }
    }
    Ok(input.questions)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InputRequest<'a> {
    pub id: &'a str,
    pub run_id: &'a str,
    pub model_request_id: &'a str,
    pub model_call_id: &'a str,
    pub call_id: &'a str,
    pub status: &'static str,
    pub questions: Vec<InputQuestion>,
    pub created_at: &'a str,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AnswerInput {
    pub request_id: String,
    pub(crate) answers: BTreeMap<String, Answer>,
}

#[derive(Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Answer {
    #[serde(skip_serializing_if = "String::is_empty")]
    option_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    text: String,
}

#[derive(Deserialize)]
struct Question {
    id: String,
    #[serde(default, deserialize_with = "option_list")]
    options: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    id: String,
}

fn option_list<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Choice>, D::Error> {
    Option::<Vec<Choice>>::deserialize(deserializer).map(Option::unwrap_or_default)
}

impl AnswerInput {
    pub(crate) fn check_request_id(&self) -> io::Result<()> {
        if !valid_request_id(&self.request_id) {
            return Err(bad("回答请求编号无效"));
        }
        Ok(())
    }

    pub(crate) fn check_answers(&self, questions: &RawValue) -> io::Result<()> {
        let questions: Vec<Question> = serde_json::from_str(questions.get())?;
        if self.answers.len() != questions.len() {
            return Err(bad("请回答全部问题"));
        }
        for question in questions {
            let answer = self
                .answers
                .get(&question.id)
                .ok_or_else(|| bad("每题请选择一个选项或填写不超过 4000 字的回答"))?;
            if answer.option_id.is_empty() == answer.text.trim().is_empty()
                || answer.text.chars().count() > 4000
            {
                return Err(bad("每题请选择一个选项或填写不超过 4000 字的回答"));
            }
            if !answer.option_id.is_empty()
                && (!answer.text.is_empty()
                    || !question
                        .options
                        .iter()
                        .any(|option| option.id == answer.option_id))
            {
                return Err(bad("回答选项无效"));
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerReceipt {
    pub user_input: Box<RawValue>,
    pub run: Box<RawValue>,
}

fn bad(message: &'static str) -> io::Error {
    reject(400, "invalid-user-input-answer", message)
}
