use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use web_time::Instant;

pub mod error;
pub mod models;
pub mod store;

use crate::error::Error;
use crate::models::flipt;
use crate::store::Store;

const DEFAULT_PERCENT: f32 = 100.0;
const DEFAULT_TOTAL_BUCKET_NUMBER: u32 = 1000;
const DEFAULT_PERCENT_MULTIPIER: f32 = DEFAULT_TOTAL_BUCKET_NUMBER as f32 / DEFAULT_PERCENT;

#[repr(C)]
#[derive(Deserialize, Clone, PartialEq, Debug, Serialize)]
pub struct EvaluationRequest {
    pub flag_key: String,
    pub entity_id: String,
    pub context: HashMap<String, String>,
}

#[derive(Serialize, Debug)]
pub struct VariantEvaluationResponse {
    pub r#match: bool,
    pub segment_keys: Vec<String>,
    pub reason: flipt::EvaluationReason,
    pub flag_key: String,
    pub variant_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant_attachment: Option<String>,
    pub request_duration_millis: f64,
    pub timestamp: DateTime<Utc>,
}

#[derive(Serialize, Debug)]
pub struct BooleanEvaluationResponse {
    pub enabled: bool,
    pub flag_key: String,
    pub reason: flipt::EvaluationReason,
    pub request_duration_millis: f64,
    pub timestamp: DateTime<Utc>,
    pub segment_keys: Vec<String>,
}

#[derive(Serialize, Debug)]
pub struct ErrorEvaluationResponse {
    pub flag_key: String,
    pub namespace_key: String,
    pub reason: flipt::ErrorEvaluationReason,
}

#[derive(Serialize, Debug)]
pub struct BatchEvaluationResponse {
    pub responses: Vec<EvaluationResponse>,
    pub request_duration_millis: f64,
}

#[derive(Serialize, Debug)]
pub struct EvaluationResponse {
    pub r#type: flipt::ResponseType,
    pub boolean_evaluation_response: Option<BooleanEvaluationResponse>,
    pub variant_evaluation_response: Option<VariantEvaluationResponse>,
    pub error_evaluation_response: Option<ErrorEvaluationResponse>,
}

impl Default for VariantEvaluationResponse {
    fn default() -> Self {
        Self {
            r#match: false,
            segment_keys: vec![],
            reason: flipt::EvaluationReason::Unknown,
            flag_key: String::from(""),
            variant_key: String::from(""),
            variant_attachment: None,
            request_duration_millis: 0.0,
            timestamp: chrono::offset::Utc::now(),
        }
    }
}

impl Default for BooleanEvaluationResponse {
    fn default() -> Self {
        Self {
            enabled: false,
            flag_key: String::from(""),
            reason: flipt::EvaluationReason::Unknown,
            request_duration_millis: 0.0,
            timestamp: chrono::offset::Utc::now(),
            segment_keys: vec![],
        }
    }
}

impl Default for ErrorEvaluationResponse {
    fn default() -> Self {
        Self {
            flag_key: String::from(""),
            namespace_key: String::from(""),
            reason: flipt::ErrorEvaluationReason::Unknown,
        }
    }
}

fn crc32_hash_parts(a: &str, b: &str) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(a.as_bytes());
    hasher.update(b.as_bytes());
    hasher.finalize()
}

pub fn variant_evaluation(
    store: &dyn Store,
    namespace: &str,
    request: &EvaluationRequest,
) -> Result<VariantEvaluationResponse, Error> {
    let start = Instant::now();
    let mut last_rank = 0;

    let flag = store
        .get_flag(namespace, &request.flag_key)
        .ok_or_else(|| {
            Error::InvalidRequest(format!(
                "failed to get flag information {}/{}",
                namespace, &request.flag_key,
            ))
        })?;

    if !matches!(flag.r#type, flipt::FlagType::Variant) {
        return Err(Error::InvalidRequest(format!(
            "{} is not a variant flag",
            &request.flag_key,
        )));
    }

    let mut variant_evaluation_response = VariantEvaluationResponse {
        flag_key: flag.key.clone(),
        ..Default::default()
    };

    if let Some(default_variant) = &flag.default_variant {
        variant_evaluation_response.reason = flipt::EvaluationReason::Default;
        variant_evaluation_response.variant_key = default_variant.key.clone();
        variant_evaluation_response.variant_attachment = default_variant.attachment.clone();
    }

    if !flag.enabled {
        variant_evaluation_response.reason = flipt::EvaluationReason::FlagDisabled;
        variant_evaluation_response.request_duration_millis = start.elapsed().as_millis() as f64;
        return Ok(variant_evaluation_response);
    }

    let evaluation_rules = store
        .get_evaluation_rules(namespace, &request.flag_key)
        .ok_or_else(|| {
            Error::Unknown(format!(
                "error getting evaluation rules for namespace {} and flag {}",
                namespace,
                request.flag_key.clone()
            ))
        })?;

    // if no rules and flag is enabled, return default variant
    if evaluation_rules.is_empty() {
        variant_evaluation_response.request_duration_millis = start.elapsed().as_millis() as f64;
        return Ok(variant_evaluation_response);
    }

    for rule in evaluation_rules {
        if rule.rank < last_rank {
            return Err(Error::InvalidRequest(format!(
                "rule rank: {} detected out of order",
                rule.rank
            )));
        }

        last_rank = rule.rank;

        let mut segment_keys: Vec<String> = vec![];
        let mut segment_matches = 0;

        for (segment_key, segment) in &rule.segments {
            let matched = matches_constraints(
                &request.context,
                &segment.constraints,
                &segment.match_type,
                &request.entity_id,
            )?;

            if matched {
                segment_keys.push(segment_key.clone());
                segment_matches += 1;
            }
        }

        if rule.segment_operator == flipt::SegmentOperator::Or {
            if segment_matches < 1 {
                continue;
            }
        } else if rule.segment_operator == flipt::SegmentOperator::And
            && rule.segments.len() != segment_matches
        {
            continue;
        }

        variant_evaluation_response.segment_keys = segment_keys;

        let distributions = store
            .get_evaluation_distributions(namespace, &rule.id)
            .ok_or_else(|| {
                Error::Unknown(format!(
                    "error getting evaluation distributions for namespace {} and rule {}",
                    namespace,
                    rule.id.clone()
                ))
            })?;

        let mut valid_distributions: Vec<flipt::EvaluationDistribution> = vec![];
        for distribution in distributions {
            if distribution.rollout > 0.0 {
                valid_distributions.push(distribution.clone());
            }
        }

        // no distributions for the rule
        // match is true here because it did match the segment/rule
        if valid_distributions.is_empty() {
            variant_evaluation_response.r#match = true;
            variant_evaluation_response.reason = flipt::EvaluationReason::Match;
            variant_evaluation_response.request_duration_millis =
                start.elapsed().as_millis() as f64;
            return Ok(variant_evaluation_response);
        }

        let mut buckets: Vec<i32> = vec![];
        let mut cumulative_rollout: f32 = 0.0;
        let total_rollout: f32 = valid_distributions.iter().map(|d| d.rollout).sum();

        for (idx, distribution) in valid_distributions.iter().enumerate() {
            let normalized_rollout = (distribution.rollout / total_rollout) * DEFAULT_PERCENT;
            cumulative_rollout += normalized_rollout;
            // truncate, as the server does, so both assign the same variant
            let mut bucket = (cumulative_rollout * DEFAULT_PERCENT_MULTIPIER) as i32;
            if idx + 1 == valid_distributions.len() {
                bucket = DEFAULT_TOTAL_BUCKET_NUMBER as i32;
            }
            buckets.push(bucket);
        }

        let bucket =
            crc32_hash_parts(&request.flag_key, &request.entity_id) % DEFAULT_TOTAL_BUCKET_NUMBER;

        buckets.sort();

        let index = match buckets.binary_search(&(bucket as i32 + 1)) {
            Ok(idx) => idx,
            Err(idx) => idx,
        };

        // if index is outside of our existing buckets then it does not match any distribution
        if index == valid_distributions.len() {
            variant_evaluation_response.r#match = false;
            variant_evaluation_response.reason = flipt::EvaluationReason::Default;
            variant_evaluation_response.request_duration_millis =
                start.elapsed().as_millis() as f64;
            return Ok(variant_evaluation_response);
        }

        let d = &valid_distributions[index];

        variant_evaluation_response.r#match = true;
        variant_evaluation_response.variant_key = d.variant_key.clone();
        variant_evaluation_response.variant_attachment = d.variant_attachment.clone();
        variant_evaluation_response.reason = flipt::EvaluationReason::Match;
        variant_evaluation_response.request_duration_millis = start.elapsed().as_millis() as f64;
        return Ok(variant_evaluation_response);
    }

    Ok(variant_evaluation_response)
}

pub fn boolean_evaluation(
    store: &dyn Store,
    namespace: &str,
    request: &EvaluationRequest,
) -> Result<BooleanEvaluationResponse, Error> {
    let start = Instant::now();
    let mut last_rank = 0;

    let flag = store
        .get_flag(namespace, &request.flag_key)
        .ok_or_else(|| {
            Error::InvalidRequest(format!(
                "failed to get flag information {}/{}",
                namespace, &request.flag_key,
            ))
        })?;

    if !matches!(flag.r#type, flipt::FlagType::Boolean) {
        return Err(Error::InvalidRequest(format!(
            "{} is not a boolean flag",
            &request.flag_key,
        )));
    }

    let evaluation_rollouts = store
        .get_evaluation_rollouts(namespace, &request.flag_key)
        .ok_or_else(|| {
            Error::Unknown(format!(
                "error getting evaluation rollouts for namespace {} and flag {}",
                namespace,
                request.flag_key.clone()
            ))
        })?;

    let rollouts_empty = evaluation_rollouts.is_empty();
    for rollout in evaluation_rollouts {
        if rollout.rank < last_rank {
            return Err(Error::InvalidRequest(format!(
                "rollout rank: {} detected out of order",
                rollout.rank
            )));
        }

        last_rank = rollout.rank;

        if let Some(threshold) = rollout.threshold {
            let normalized_value =
                (crc32_hash_parts(&request.entity_id, &request.flag_key) % 100) as f32;

            if normalized_value < threshold.percentage {
                return Ok(BooleanEvaluationResponse {
                    enabled: threshold.value,
                    flag_key: flag.key.clone(),
                    reason: flipt::EvaluationReason::Match,
                    request_duration_millis: start.elapsed().as_millis() as f64,
                    timestamp: chrono::offset::Utc::now(),
                    segment_keys: vec![],
                });
            }
        } else if let Some(segment) = rollout.segment {
            let mut segment_matches = 0;
            let mut segments = vec![];

            for segment_data in segment.segments.values() {
                let matched = matches_constraints(
                    &request.context,
                    &segment_data.constraints,
                    &segment_data.match_type,
                    &request.entity_id,
                )?;

                if matched {
                    segments.push(segment_data.segment_key.clone());
                    segment_matches += 1;
                }
            }

            if segment.segment_operator == flipt::SegmentOperator::Or {
                if segment_matches < 1 {
                    continue;
                }
            } else if segment.segment_operator == flipt::SegmentOperator::And
                && segment.segments.len() != segment_matches
            {
                continue;
            }

            return Ok(BooleanEvaluationResponse {
                enabled: segment.value,
                flag_key: flag.key.clone(),
                reason: flipt::EvaluationReason::Match,
                request_duration_millis: start.elapsed().as_millis() as f64,
                timestamp: chrono::offset::Utc::now(),
                segment_keys: segments,
            });
        }
    }

    let reason = match (flag.enabled, rollouts_empty) {
        (false, true) => flipt::EvaluationReason::FlagDisabled,
        (_, _) => flipt::EvaluationReason::Default,
    };

    Ok(BooleanEvaluationResponse {
        enabled: flag.enabled,
        flag_key: flag.key.clone(),
        reason,
        request_duration_millis: start.elapsed().as_millis() as f64,
        timestamp: chrono::offset::Utc::now(),
        segment_keys: vec![],
    })
}

pub fn batch_evaluation(
    store: &dyn Store,
    namespace: &str,
    requests: Vec<EvaluationRequest>,
) -> Result<BatchEvaluationResponse, Error> {
    let start = Instant::now();

    let mut evaluation_responses: Vec<EvaluationResponse> = vec![];
    for request in requests {
        let flag = match store.get_flag(namespace, &request.flag_key) {
            Some(f) => f,
            None => {
                evaluation_responses.push(EvaluationResponse {
                    r#type: flipt::ResponseType::Error,
                    boolean_evaluation_response: None,
                    variant_evaluation_response: None,
                    error_evaluation_response: Some(ErrorEvaluationResponse {
                        flag_key: request.flag_key.clone(),
                        namespace_key: namespace.to_string(),
                        reason: flipt::ErrorEvaluationReason::NotFound,
                    }),
                });
                continue;
            }
        };

        match flag.r#type {
            flipt::FlagType::Boolean => {
                let boolean_evaluation = boolean_evaluation(store, namespace, &request)?;
                evaluation_responses.push(EvaluationResponse {
                    r#type: flipt::ResponseType::Boolean,
                    boolean_evaluation_response: Some(boolean_evaluation),
                    variant_evaluation_response: None,
                    error_evaluation_response: None,
                });
            }
            flipt::FlagType::Variant => {
                let variant_evaluation = variant_evaluation(store, namespace, &request)?;
                evaluation_responses.push(EvaluationResponse {
                    r#type: flipt::ResponseType::Variant,
                    boolean_evaluation_response: None,
                    variant_evaluation_response: Some(variant_evaluation),
                    error_evaluation_response: None,
                });
            }
        }
    }

    Ok(BatchEvaluationResponse {
        responses: evaluation_responses,
        request_duration_millis: start.elapsed().as_millis() as f64,
    })
}

fn matches_constraints(
    eval_context: &HashMap<String, String>,
    constraints: &Vec<flipt::EvaluationConstraint>,
    segment_match_type: &flipt::SegmentMatchType,
    entity_id: &str,
) -> Result<bool, Error> {
    let mut constraint_matches: usize = 0;
    for constraint in constraints {
        let value = eval_context
            .get(&constraint.property)
            .unwrap_or(&String::new())
            .to_string();

        let matched = match constraint.r#type {
            flipt::ConstraintComparisonType::String => matches_string(constraint, &value),
            flipt::ConstraintComparisonType::Number => {
                matches_number(constraint, &value).unwrap_or(false)
            }
            flipt::ConstraintComparisonType::Boolean => {
                matches_boolean(constraint, &value).unwrap_or(false)
            }
            flipt::ConstraintComparisonType::DateTime => {
                matches_datetime(constraint, &value).unwrap_or(false)
            }
            flipt::ConstraintComparisonType::EntityId => matches_string(constraint, entity_id),
            _ => {
                return Ok(false);
            }
        };

        if matched {
            constraint_matches += 1;

            if segment_match_type == &flipt::SegmentMatchType::Any {
                break;
            } else {
                continue;
            }
        } else if segment_match_type == &flipt::SegmentMatchType::All {
            break;
        } else {
            continue;
        }
    }

    let is_match = match segment_match_type {
        flipt::SegmentMatchType::All => constraints.len() == constraint_matches,
        flipt::SegmentMatchType::Any => constraints.is_empty() || constraint_matches != 0,
    };

    Ok(is_match)
}

fn oneof_string(v: &str, values: &str) -> bool {
    match serde_json::from_str::<Vec<&str>>(values) {
        Ok(values) => values.contains(&v),
        Err(_) => false,
    }
}

fn matches_string(evaluation_constraint: &flipt::EvaluationConstraint, v: &str) -> bool {
    let operator = evaluation_constraint.operator.as_str();

    match operator {
        "empty" => {
            return v.trim().is_empty();
        }
        "notempty" => {
            return !v.trim().is_empty();
        }
        _ => {}
    }

    if v.is_empty() {
        return false;
    }

    let value = evaluation_constraint.value.as_str();
    match operator {
        "eq" => v == value,
        "neq" => v != value,
        "prefix" => v.trim().starts_with(value),
        "suffix" => v.trim().ends_with(value),
        "isoneof" => match &evaluation_constraint.parsed {
            flipt::ParsedValue::Strings(Some(values)) => values.iter().any(|s| s == v),
            flipt::ParsedValue::Strings(None) => false,
            _ => oneof_string(v, value),
        },
        "isnotoneof" => !match &evaluation_constraint.parsed {
            flipt::ParsedValue::Strings(Some(values)) => values.iter().any(|s| s == v),
            flipt::ParsedValue::Strings(None) => false,
            _ => oneof_string(v, value),
        },
        "contains" => v.contains(value),
        "notcontains" => !v.contains(value),
        _ => false,
    }
}

fn oneof_number(v: f64, values: &str) -> Result<bool, Error> {
    match serde_json::from_str::<Vec<f64>>(values) {
        Ok(values) => Ok(values.contains(&v)),
        Err(err) => Err(Error::InvalidRequest(format!(
            "error parsing numbers {values}: {err}"
        )))?,
    }
}

fn matches_number(
    evaluation_constraint: &flipt::EvaluationConstraint,
    v: &str,
) -> Result<bool, Error> {
    let operator = evaluation_constraint.operator.as_str();

    match operator {
        "notpresent" => {
            return Ok(v.trim().is_empty());
        }
        "present" => {
            return Ok(!v.trim().is_empty());
        }
        _ => {}
    }

    if v.is_empty() {
        return Ok(false);
    }

    let v_number = match v.parse::<f64>() {
        Ok(v) => v,
        Err(err) => Err(Error::InvalidRequest(format!(
            "error parsing number {v}: {err}"
        )))?,
    };

    match operator {
        "isoneof" => {
            return match &evaluation_constraint.parsed {
                flipt::ParsedValue::Numbers(Some(values)) => Ok(values.contains(&v_number)),
                flipt::ParsedValue::Numbers(None) => Err(Error::InvalidRequest(format!(
                    "error parsing numbers {}",
                    evaluation_constraint.value
                ))),
                _ => oneof_number(v_number, &evaluation_constraint.value),
            };
        }
        "isnotoneof" => {
            let res = match &evaluation_constraint.parsed {
                flipt::ParsedValue::Numbers(Some(values)) => Ok(values.contains(&v_number)),
                flipt::ParsedValue::Numbers(None) => Err(Error::InvalidRequest(format!(
                    "error parsing numbers {}",
                    evaluation_constraint.value
                ))),
                _ => oneof_number(v_number, &evaluation_constraint.value),
            };
            return res.map(|v| !v);
        }
        _ => {}
    }

    let value_number = match &evaluation_constraint.parsed {
        flipt::ParsedValue::Number(Some(v)) => *v,
        flipt::ParsedValue::Number(None) => {
            return Err(Error::InvalidRequest(format!(
                "error parsing number {}",
                evaluation_constraint.value
            )));
        }
        _ => match evaluation_constraint.value.parse::<f64>() {
            Ok(v) => v,
            Err(err) => Err(Error::InvalidRequest(format!(
                "error parsing number {}: {}",
                evaluation_constraint.value, err
            )))?,
        },
    };

    match operator {
        "eq" => Ok(v_number == value_number),
        "neq" => Ok(v_number != value_number),
        "lt" => Ok(v_number < value_number),
        "lte" => Ok(v_number <= value_number),
        "gt" => Ok(v_number > value_number),
        "gte" => Ok(v_number >= value_number),
        _ => Ok(false),
    }
}

/// Parses boolean strings matching Go's `strconv.ParseBool`, as used by the
/// Flipt server.
fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn matches_boolean(
    evaluation_constraint: &flipt::EvaluationConstraint,
    v: &str,
) -> Result<bool, Error> {
    let operator = evaluation_constraint.operator.as_str();

    match operator {
        "notpresent" => {
            return Ok(v.trim().is_empty());
        }
        "present" => {
            return Ok(!v.trim().is_empty());
        }
        _ => {}
    }

    if v.is_empty() {
        return Ok(false);
    }

    let v_bool = parse_bool(v).ok_or_else(|| {
        Error::InvalidRequest(format!("error parsing boolean {v}: invalid boolean value"))
    })?;

    match operator {
        "true" => Ok(v_bool),
        "false" => Ok(!v_bool),
        _ => Ok(false),
    }
}

/// Parses RFC 3339 timestamps and plain `YYYY-MM-DD` dates (interpreted as
/// midnight UTC), matching the Flipt server's `tryParseDateTime`.
pub(crate) fn parse_datetime(v: &str) -> Result<i64, chrono::ParseError> {
    match DateTime::parse_from_rfc3339(v) {
        Ok(t) => Ok(t.timestamp()),
        Err(e) => match NaiveDate::parse_from_str(v, "%Y-%m-%d") {
            Ok(d) => Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp()),
            Err(_) => Err(e),
        },
    }
}

fn matches_datetime(
    evaluation_constraint: &flipt::EvaluationConstraint,
    v: &str,
) -> Result<bool, Error> {
    let operator = evaluation_constraint.operator.as_str();

    match operator {
        "notpresent" => {
            return Ok(v.trim().is_empty());
        }
        "present" => {
            return Ok(!v.trim().is_empty());
        }
        _ => {}
    }

    if v.is_empty() {
        return Ok(false);
    }

    let d = match parse_datetime(v) {
        Ok(t) => t,
        Err(e) => Err(Error::InvalidRequest(format!(
            "error parsing time {v}: {e}"
        )))?,
    };

    let value = match &evaluation_constraint.parsed {
        flipt::ParsedValue::DateTime(Some(t)) => *t,
        flipt::ParsedValue::DateTime(None) => {
            return Err(Error::InvalidRequest(format!(
                "error parsing time {}",
                evaluation_constraint.value
            )));
        }
        _ => match parse_datetime(&evaluation_constraint.value) {
            Ok(t) => t,
            Err(e) => Err(Error::InvalidRequest(format!(
                "error parsing time {}: {}",
                evaluation_constraint.value, e
            )))?,
        },
    };

    match operator {
        "eq" => Ok(d == value),
        "neq" => Ok(d != value),
        "lt" => Ok(d < value),
        "lte" => Ok(d <= value),
        "gt" => Ok(d > value),
        "gte" => Ok(d >= value),
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::flipt::RolloutSegment;
    use crate::store::MockStore;

    macro_rules! matches_string_tests {
        ($($name:ident: $value:expr,)*) => {
        $(
            #[test]
            fn $name() {
                let (first, second, expected) = $value;
                assert_eq!(expected, matches_string(first, second));
            }
        )*
        }
    }

    macro_rules! matches_datetime_tests {
        ($($name:ident: $value:expr,)*) => {
        $(
            #[test]
            fn $name() {
                let (first, second, expected) = $value;
                assert_eq!(expected, matches_datetime(first, second).unwrap());
            }
        )*
        }
    }

    macro_rules! matches_number_tests {
        ($($name:ident: $value:expr,)*) => {
        $(
            #[test]
            fn $name() {
                let (first, second, expected) = $value;
                assert_eq!(expected, matches_number(first, second).unwrap());
            }
        )*
        }
    }

    fn constraint(
        r#type: flipt::ConstraintComparisonType,
        operator: &str,
        value: &str,
    ) -> flipt::EvaluationConstraint {
        flipt::EvaluationConstraint {
            r#type,
            property: String::from("p"),
            operator: String::from(operator),
            value: String::from(value),
            ..Default::default()
        }
    }

    #[test]
    fn whitespace_only_values_are_trimmed_like_server() {
        use flipt::ConstraintComparisonType as T;

        assert!(matches_string(&constraint(T::String, "empty", ""), "  \t"));
        assert!(!matches_string(&constraint(T::String, "notempty", ""), " "));
        assert!(matches_string(
            &constraint(T::String, "prefix", "ab"),
            "  abc"
        ));
        assert!(matches_string(
            &constraint(T::String, "suffix", "bc"),
            "abc  "
        ));

        let (np, p) = (
            constraint(T::Number, "notpresent", ""),
            constraint(T::Number, "present", ""),
        );
        assert!(matches_number(&np, " ").unwrap());
        assert!(!matches_number(&p, " ").unwrap());

        let (np, p) = (
            constraint(T::Boolean, "notpresent", ""),
            constraint(T::Boolean, "present", ""),
        );
        assert!(matches_boolean(&np, " ").unwrap());
        assert!(!matches_boolean(&p, " ").unwrap());

        let (np, p) = (
            constraint(T::DateTime, "notpresent", ""),
            constraint(T::DateTime, "present", ""),
        );
        assert!(matches_datetime(&np, " ").unwrap());
        assert!(!matches_datetime(&p, " ").unwrap());
    }

    matches_string_tests! {
        string_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("eq"),
            value: String::from("number"),
            ..Default::default()
        }, "number", true),
        string_neq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("neq"),
            value: String::from("number"),
            ..Default::default()
        }, "num", true),
        string_prefix: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("prefix"),
            value: String::from("num"),
            ..Default::default()
        }, "number", true),
        string_suffix: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("suffix"),
            value: String::from("ber"),
            ..Default::default()
        }, "number", true),
        string_isoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from(r#"["1", "2"]"#),
            ..Default::default()
        }, "2", true),
        string_isoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from(r#"["1", "2"]"#),
            ..Default::default()
        }, "3", false),
        string_isnotoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from(r#"["1", "2"]"#),
            ..Default::default()
        }, "2", false),
        string_isnotoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from(r#"["1", "2"]"#),
            ..Default::default()
        }, "3", true),
        string_contains: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("contains"),
            value: String::from("num"),
            ..Default::default()
        }, "number", true),
        string_contains_false: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("contains"),
            value: String::from("num"),
            ..Default::default()
        }, "x", false),
        string_notcontains: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("notcontains"),
            value: String::from("num"),
            ..Default::default()
        }, "x", true),
        string_notcontains_false: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("notcontains"),
            value: String::from("num"),
            ..Default::default()
        }, "number", false),

    }

    matches_datetime_tests! {
        datetime_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("eq"),
            value: String::from("2006-01-02T15:04:05Z"),
            ..Default::default()
        }, "2006-01-02T15:04:05Z", true),
        datetime_neq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("neq"),
            value: String::from("2006-01-02T15:04:05Z"),
            ..Default::default()
        }, "2006-01-02T15:03:05Z", true),
        datetime_lt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("lt"),
            value: String::from("2006-01-02T15:04:05Z"),
            ..Default::default()
        }, "2006-01-02T14:03:05Z", true),
        datetime_gt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("gt"),
            value: String::from("2006-01-02T15:04:05Z"),
            ..Default::default()
        }, "2006-01-02T16:03:05Z", true),
        datetime_lte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("lte"),
            value: String::from("2006-01-02T15:04:05Z"),
            ..Default::default()
        }, "2006-01-02T15:04:05Z", true),
        datetime_gte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("gte"),
            value: String::from("2006-01-02T15:04:05Z"),
            ..Default::default()
        }, "2006-01-02T16:03:05Z", true),
        datetime_date_only_value_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("eq"),
            value: String::from("2006-01-02"),
            ..Default::default()
        }, "2006-01-02T00:00:00Z", true),
        datetime_date_only_value_gt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("gt"),
            value: String::from("2006-01-02"),
            ..Default::default()
        }, "2006-01-02T15:04:05Z", true),
        datetime_date_only_context_lt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("lt"),
            value: String::from("2006-01-03T00:00:00Z"),
            ..Default::default()
        }, "2006-01-02", true),
        datetime_date_only_both_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("eq"),
            value: String::from("2006-01-02"),
            ..Default::default()
        }, "2006-01-02", true),

    }

    matches_number_tests! {
        number_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("eq"),
            value: String::from("1"),
            ..Default::default()
        }, "1", true),
        number_neq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("neq"),
            value: String::from("1"),
            ..Default::default()
        }, "0", true),
        number_lt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("lt"),
            value: String::from("4"),
            ..Default::default()
        }, "3", true),
        number_gt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("gt"),
            value: String::from("3"),
            ..Default::default()
        }, "4", true),
        number_lte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("date"),
            operator: String::from("lte"),
            value: String::from("3"),
            ..Default::default()
        }, "3", true),
        number_gte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("date"),
            operator: String::from("gte"),
            value: String::from("3"),
            ..Default::default()
        }, "4", true),
        number_isoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from("[1, 2]"),
            ..Default::default()
        }, "2", true),
        number_isoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from("[1, 2]"),
            ..Default::default()
        }, "3", false),
        number_isnotoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from("[1, 2]"),
            ..Default::default()
        }, "2", false),
        number_isnotoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from("[1, 2]"),
            ..Default::default()
        }, "3", true),
    }

    #[test]
    fn test_matches_boolean_success() {
        let value_one = matches_boolean(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::Boolean,
                property: String::from("fizz"),
                operator: String::from("true"),
                value: "".into(),
                ..Default::default()
            },
            "true",
        )
        .expect("boolean should be parsed correctly");

        assert!(value_one);

        let value_two = matches_boolean(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::Boolean,
                property: String::from("fizz"),
                operator: String::from("false"),
                value: "".into(),
                ..Default::default()
            },
            "false",
        )
        .expect("boolean should be parsed correctly");

        assert!(value_two);
    }

    #[test]
    fn test_matches_boolean_failure() {
        let result = matches_boolean(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::Boolean,
                property: String::from("fizz"),
                operator: String::from("true"),
                value: "".into(),
                ..Default::default()
            },
            "blah",
        );

        assert!(result.is_err());
        assert_eq!(
            result.err().unwrap().to_string(),
            "invalid request: error parsing boolean blah: invalid boolean value"
        );
    }

    #[test]
    fn test_matches_boolean_parse_bool_forms() {
        let true_constraint = constraint(flipt::ConstraintComparisonType::Boolean, "true", "");
        let false_constraint = constraint(flipt::ConstraintComparisonType::Boolean, "false", "");

        for v in ["1", "t", "T", "TRUE", "true", "True"] {
            assert!(
                matches_boolean(&true_constraint, v).unwrap(),
                "expected {v:?} to match `true`"
            );
            assert!(
                !matches_boolean(&false_constraint, v).unwrap(),
                "expected {v:?} not to match `false`"
            );
        }

        for v in ["0", "f", "F", "FALSE", "false", "False"] {
            assert!(
                matches_boolean(&false_constraint, v).unwrap(),
                "expected {v:?} to match `false`"
            );
            assert!(
                !matches_boolean(&true_constraint, v).unwrap(),
                "expected {v:?} not to match `true`"
            );
        }

        for v in ["yes", "no", "2", " true", "true ", "tRuE"] {
            assert!(
                matches_boolean(&true_constraint, v).is_err(),
                "expected {v:?} to fail boolean parsing"
            );
        }
    }

    #[test]
    fn test_matches_number_float_and_large_values() {
        let constraint = |operator: &str, value: &str| flipt::EvaluationConstraint {
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from(operator),
            value: String::from(value),
            ..Default::default()
        };

        assert!(matches_number(&constraint("gt", "1.5"), "2.5").unwrap());
        assert!(!matches_number(&constraint("lt", "1.5"), "2.5").unwrap());
        assert!(matches_number(&constraint("eq", "0.5"), "0.5").unwrap());
        assert!(matches_number(&constraint("gte", "3000000000"), "3000000001").unwrap());
        assert!(matches_number(&constraint("isoneof", "[1.5, 2.5]"), "2.5").unwrap());
        assert!(matches_number(&constraint("isnotoneof", "[1.5, 2.5]"), "3").unwrap());
    }

    #[test]
    fn test_matches_number_failure() {
        let result_one = matches_number(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::Number,
                property: String::from("number"),
                operator: String::from("eq"),
                value: String::from("9"),
                ..Default::default()
            },
            "notanumber",
        );

        assert!(result_one.is_err());
        assert_eq!(
            result_one.err().unwrap().to_string(),
            "invalid request: error parsing number notanumber: invalid float literal"
        );

        let result_two = matches_number(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::Number,
                property: String::from("number"),
                operator: String::from("eq"),
                value: String::from("notanumber"),
                ..Default::default()
            },
            "9",
        );

        assert!(result_two.is_err());
        assert_eq!(
            result_two.err().unwrap().to_string(),
            "invalid request: error parsing number notanumber: invalid float literal"
        );
    }

    #[test]
    fn test_matches_datetime_failure() {
        let result_one = matches_datetime(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::String,
                property: String::from("date"),
                operator: String::from("eq"),
                value: String::from("blah"),
                ..Default::default()
            },
            "2006-01-02T15:04:05Z",
        );

        assert!(result_one.is_err());
        assert!(result_one
            .err()
            .unwrap()
            .to_string()
            .contains("invalid request: error parsing time blah: "));

        let result_two = matches_datetime(
            &flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::String,
                property: String::from("date"),
                operator: String::from("eq"),
                value: String::from("2006-01-02T15:04:05Z"),
                ..Default::default()
            },
            "blah",
        );

        assert!(result_two.is_err());
        assert!(result_two
            .err()
            .unwrap()
            .to_string()
            .contains("invalid request: error parsing time blah: "));
    }

    #[test]
    fn test_entity_id_match() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::EntityId,
                    property: String::from("entityId"),
                    operator: String::from("eq"),
                    value: String::from("user@flipt.io"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::Or,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let context: HashMap<String, String> = HashMap::new();

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("user@flipt.io"),
                context,
            },
        );
        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_flag_disabled() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: false,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(!v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::FlagDisabled);
        assert_eq!(v.variant_key, String::from(""));
        assert_eq!(v.variant_attachment, None);
    }

    #[test]
    fn test_evaluator_flag_disabled_default_variant() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: false,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: Some(flipt::Variant {
                    id: String::from("1"),
                    key: String::from("default"),
                    attachment: Some(serde_json::json!({"key": "value"}).to_string()),
                }),
            })
        });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(!v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::FlagDisabled);
        assert_eq!(v.variant_key, String::from("default"));
        assert_eq!(
            v.variant_attachment,
            Some(serde_json::json!({"key": "value"}).to_string())
        );
    }

    // Segment Match Type ALL
    #[test]
    fn test_evaluator_match_all_no_variants_no_distributions() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::Or,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );
        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_match_all_no_distributions_default_variant() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: Some(flipt::Variant {
                    id: String::from("1"),
                    key: String::from("default"),
                    attachment: Some(serde_json::json!({"key": "value"}).to_string()),
                }),
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::Or,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );
        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
        assert_eq!(v.variant_key, String::from("default"));
        assert_eq!(
            v.variant_attachment,
            Some(serde_json::json!({"key": "value"}).to_string())
        );
    }

    #[test]
    fn test_evaluator_match_all_multiple_segments() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        segments.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("company"),
                    operator: String::from("eq"),
                    value: String::from("flipt"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));
        context.insert(String::from("company"), String::from("flipt"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("boz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(!v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Unknown);
        assert!(v.segment_keys.is_empty());
    }

    #[test]
    fn test_evaluator_match_all_distribution_not_matched() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );
        segments.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("admin"),
                    operator: String::from("true"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![flipt::EvaluationDistribution {
                    rule_id: String::from("1"),
                    variant_key: String::from("variant1"),
                    variant_attachment: None,
                    rollout: 1.0,
                }])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));
        context.insert(String::from("admin"), String::from("true"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("123"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
    }

    #[test]
    fn test_evaluator_distribution_bucket_truncates_like_server() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("flag"),
                enabled: true,
                description: None,
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        mock_store.expect_get_evaluation_rules().returning(|_, _| {
            let segments = HashMap::from([(
                String::from("segment1"),
                flipt::EvaluationSegment {
                    segment_key: String::from("segment1"),
                    match_type: flipt::SegmentMatchType::All,
                    constraints: vec![],
                },
            )]);

            Some(vec![flipt::EvaluationRule {
                id: String::from("1"),
                flag_key: String::from("flag"),
                segments,
                rank: 1,
                segment_operator: flipt::SegmentOperator::And,
            }])
        });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(
                    [
                        ("variant1", 33.33),
                        ("variant2", 33.33),
                        ("variant3", 33.34),
                    ]
                    .into_iter()
                    .map(|(key, rollout)| flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from(key),
                        variant_attachment: None,
                        rollout,
                    })
                    .collect(),
                )
            });

        // crc32("flaguser-148") % 1000 == 666, the first bucket of variant3:
        // the server truncates the 66.66% cumulative rollout to bucket 666.
        let v = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("flag"),
                entity_id: String::from("user-148"),
                context: HashMap::new(),
            },
        )
        .unwrap();

        assert_eq!(v.variant_key, String::from("variant3"));
    }

    #[test]
    fn test_evaluator_three_way_split_cumulative_truncation_covers_all_buckets() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("bar"),
                    operator: String::from("eq"),
                    value: String::from("baz"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 33.33,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        variant_attachment: None,
                        rollout: 33.33,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant3"),
                        variant_attachment: None,
                        rollout: 33.34,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let mut variant_keys_seen: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for i in 0..1000_u32 {
            let entity_id = i.to_string();
            let variant = variant_evaluation(
                &mock_store,
                "default",
                &EvaluationRequest {
                    flag_key: String::from("foo"),
                    entity_id: entity_id.clone(),
                    context: context.clone(),
                },
            );
            assert!(variant.is_ok(), "entity_id {} should evaluate", entity_id);
            let v = variant.unwrap();
            assert!(
                v.r#match,
                "entity_id {} should match a distribution",
                entity_id
            );
            assert!(
                matches!(v.variant_key.as_str(), "variant1" | "variant2" | "variant3"),
                "entity_id {} got unexpected variant_key {}",
                entity_id,
                v.variant_key
            );
            variant_keys_seen.insert(v.variant_key);
        }
        assert_eq!(
            variant_keys_seen.len(),
            3,
            "all three variants should be assigned"
        );
    }

    #[test]
    fn test_evaluator_three_way_split_50_30_20_mapping() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("bar"),
                enabled: true,
                description: Some(String::from("bar flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("bar"),
                    operator: String::from("eq"),
                    value: String::from("baz"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("bar"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v2"),
                        variant_attachment: None,
                        rollout: 30.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v3"),
                        variant_attachment: None,
                        rollout: 20.0,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let mut counts: HashMap<String, u32> = HashMap::new();
        counts.insert(String::from("v1"), 0);
        counts.insert(String::from("v2"), 0);
        counts.insert(String::from("v3"), 0);

        for i in 0..1000_u32 {
            let entity_id = i.to_string();
            let variant = variant_evaluation(
                &mock_store,
                "default",
                &EvaluationRequest {
                    flag_key: String::from("bar"),
                    entity_id: entity_id.clone(),
                    context: context.clone(),
                },
            );
            assert!(variant.is_ok(), "entity_id {} should evaluate", entity_id);
            let v = variant.unwrap();
            assert!(
                v.r#match,
                "entity_id {} should match a distribution",
                entity_id
            );
            assert!(
                matches!(v.variant_key.as_str(), "v1" | "v2" | "v3"),
                "entity_id {} got unexpected variant_key {}",
                entity_id,
                v.variant_key
            );
            *counts.get_mut(&v.variant_key).unwrap() += 1;
        }

        let v1 = counts.get("v1").copied().unwrap();
        let v2 = counts.get("v2").copied().unwrap();
        let v3 = counts.get("v3").copied().unwrap();
        assert!(
            (450..=550).contains(&v1),
            "v1 (50%) should get ~500, got {}",
            v1
        );
        assert!(
            (250..=350).contains(&v2),
            "v2 (30%) should get ~300, got {}",
            v2
        );
        assert!(
            (150..=250).contains(&v3),
            "v3 (20%) should get ~200, got {}",
            v3
        );
        assert_eq!(v1 + v2 + v3, 1000, "all 1000 entities should be assigned");
    }

    #[test]
    fn test_evaluator_two_way_split_normalized_under_100() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("baz"),
                enabled: true,
                description: Some(String::from("baz flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("bar"),
                    operator: String::from("eq"),
                    value: String::from("baz"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("baz"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v1"),
                        variant_attachment: None,
                        rollout: 10.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v2"),
                        variant_attachment: None,
                        rollout: 20.0,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let mut counts: HashMap<String, u32> = HashMap::new();
        counts.insert(String::from("v1"), 0);
        counts.insert(String::from("v2"), 0);

        for i in 0..1000_u32 {
            let entity_id = i.to_string();
            let variant = variant_evaluation(
                &mock_store,
                "default",
                &EvaluationRequest {
                    flag_key: String::from("baz"),
                    entity_id: entity_id.clone(),
                    context: context.clone(),
                },
            );
            assert!(variant.is_ok(), "entity_id {} should evaluate", entity_id);
            let v = variant.unwrap();
            assert!(
                v.r#match,
                "entity_id {} should match a distribution",
                entity_id
            );
            assert!(
                matches!(v.variant_key.as_str(), "v1" | "v2"),
                "entity_id {} got unexpected variant_key {}",
                entity_id,
                v.variant_key
            );
            *counts.get_mut(&v.variant_key).unwrap() += 1;
        }

        let v1 = counts.get("v1").copied().unwrap();
        let v2 = counts.get("v2").copied().unwrap();
        assert!(
            (300..=366).contains(&v1),
            "v1 (~33.33%) should get ~333, got {}",
            v1
        );
        assert!(
            (634..=700).contains(&v2),
            "v2 (~66.67%) should get ~667, got {}",
            v2
        );
        assert_eq!(v1 + v2, 1000, "all 1000 entities should be assigned");
    }

    #[test]
    fn test_evaluator_two_way_split_normalized_over_100() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("qux"),
                enabled: true,
                description: Some(String::from("qux flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("bar"),
                    operator: String::from("eq"),
                    value: String::from("baz"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("qux"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v1"),
                        variant_attachment: None,
                        rollout: 80.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("v2"),
                        variant_attachment: None,
                        rollout: 40.0,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let mut counts: HashMap<String, u32> = HashMap::new();
        counts.insert(String::from("v1"), 0);
        counts.insert(String::from("v2"), 0);

        for i in 0..1000_u32 {
            let entity_id = i.to_string();
            let variant = variant_evaluation(
                &mock_store,
                "default",
                &EvaluationRequest {
                    flag_key: String::from("qux"),
                    entity_id: entity_id.clone(),
                    context: context.clone(),
                },
            );
            assert!(variant.is_ok(), "entity_id {} should evaluate", entity_id);
            let v = variant.unwrap();
            assert!(
                v.r#match,
                "entity_id {} should match a distribution",
                entity_id
            );
            assert!(
                matches!(v.variant_key.as_str(), "v1" | "v2"),
                "entity_id {} got unexpected variant_key {}",
                entity_id,
                v.variant_key
            );
            *counts.get_mut(&v.variant_key).unwrap() += 1;
        }

        let v1 = counts.get("v1").copied().unwrap();
        let v2 = counts.get("v2").copied().unwrap();
        assert!(
            (600..=700).contains(&v1),
            "v1 (~66.67%) should get ~667, got {}",
            v1
        );
        assert!(
            (300..=400).contains(&v2),
            "v2 (~33.33%) should get ~333, got {}",
            v2
        );
        assert_eq!(v1 + v2, 1000, "all 1000 entities should be assigned");
    }

    #[test]
    fn test_evaluator_match_all_single_variant_distribution() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );
        segments.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("admin"),
                    operator: String::from("true"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![flipt::EvaluationDistribution {
                    rule_id: String::from("1"),
                    variant_key: String::from("variant1"),
                    variant_attachment: Some(String::from(r#"{"foo": "bar"}"#)),
                    rollout: 100.0,
                }])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));
        context.insert(String::from("admin"), String::from("true"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("123"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(
            v.variant_attachment,
            Some(String::from(r#"{"foo": "bar"}"#))
        );
        assert!(v
            .segment_keys
            .iter()
            .any(|segment_key| segment_key == "segment1"),);
        assert!(v
            .segment_keys
            .iter()
            .any(|segment_key| segment_key == "segment2"),);
    }

    #[test]
    fn test_evaluator_match_all_rollout_distribution() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("2"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant2"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_match_all_rollout_distribution_multi_rule() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::Boolean,
                        property: String::from("premium_user"),
                        operator: String::from("true"),
                        value: String::from(""),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        let mut segments_two: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments_two.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![
                    flipt::EvaluationRule {
                        id: String::from("1"),
                        flag_key: String::from("foo"),
                        segments: segments.clone(),
                        rank: 1,
                        segment_operator: flipt::SegmentOperator::And,
                    },
                    flipt::EvaluationRule {
                        id: String::from("2"),
                        flag_key: String::from("foo"),
                        segments: segments_two.clone(),
                        rank: 2,
                        segment_operator: flipt::SegmentOperator::And,
                    },
                ])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("premium_user"), String::from("true"));
        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_match_all_no_constraints() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::All,
                constraints: vec![],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let context: HashMap<String, String> = HashMap::new();

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("10"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("01"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant2"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    // Segment Match Type ANY
    #[test]
    fn test_evaluator_match_any_no_variants_no_distributions() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::Or,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_match_any_no_distributions_default_variant() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: Some(flipt::Variant {
                    id: String::from("1"),
                    key: String::from("default"),
                    attachment: Some(serde_json::json!({"key": "value"}).to_string()),
                }),
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::Or,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
        assert_eq!(v.variant_key, String::from("default"));
        assert_eq!(
            v.variant_attachment,
            Some(serde_json::json!({"key": "value"}).to_string())
        );
    }

    #[test]
    fn test_evaluator_match_any_multiple_segments() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );
        segments.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("company"),
                    operator: String::from("eq"),
                    value: String::from("flipt"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| Some(vec![]));

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("company"), String::from("flipt"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("boz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("entity"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(!v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Unknown);
        assert!(v.segment_keys.is_empty());
    }

    #[test]
    fn test_evaluator_match_any_distribution_not_matched() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );
        segments.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("admin"),
                    operator: String::from("true"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![flipt::EvaluationDistribution {
                    rule_id: String::from("1"),
                    variant_key: String::from("variant1"),
                    variant_attachment: None,
                    rollout: 1.0,
                }])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("admin"), String::from("true"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("123"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
    }

    #[test]
    fn test_evaluator_match_any_single_variant_distribution() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );
        segments.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("admin"),
                    operator: String::from("true"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![flipt::EvaluationDistribution {
                    rule_id: String::from("1"),
                    variant_key: String::from("variant1"),
                    variant_attachment: Some(String::from(r#"{"foo": "bar"}"#)),
                    rollout: 100.0,
                }])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));
        context.insert(String::from("admin"), String::from("true"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("123"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(
            v.variant_attachment,
            Some(String::from(r#"{"foo": "bar"}"#))
        );
    }

    #[test]
    fn test_evaluator_match_any_rollout_distribution() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("bar"),
                        operator: String::from("eq"),
                        value: String::from("baz"),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("2"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant2"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_match_any_rollout_distribution_multi_rule() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::Boolean,
                        property: String::from("premium_user"),
                        operator: String::from("true"),
                        value: String::from(""),
                        ..Default::default()
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
                        ..Default::default()
                    },
                ],
            },
        );

        let mut segments_two: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments_two.insert(
            String::from("segment2"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment2"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![
                    flipt::EvaluationRule {
                        id: String::from("1"),
                        flag_key: String::from("foo"),
                        segments: segments.clone(),
                        rank: 1,
                        segment_operator: flipt::SegmentOperator::And,
                    },
                    flipt::EvaluationRule {
                        id: String::from("2"),
                        flag_key: String::from("foo"),
                        segments: segments_two.clone(),
                        rank: 2,
                        segment_operator: flipt::SegmentOperator::And,
                    },
                ])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("premium_user"), String::from("true"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_match_any_no_constraints() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 50.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("10"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant1"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("01"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant2"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);

        context.insert(String::from("foo"), String::from("bar"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("01"),
                context,
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant2"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    // Test cases where rollouts have a zero value
    #[test]
    fn test_evaluator_first_rollout_rule_zero() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("bar"),
                    operator: String::from("eq"),
                    value: String::from("baz"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 0.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 100.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant2"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_evaluator_multiple_zero_rollout_distributions() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Variant,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::String,
                    property: String::from("bar"),
                    operator: String::from("eq"),
                    value: String::from("baz"),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rules()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRule {
                    id: String::from("1"),
                    flag_key: String::from("foo"),
                    segments: segments.clone(),
                    rank: 1,
                    segment_operator: flipt::SegmentOperator::And,
                }])
            });

        mock_store
            .expect_get_evaluation_distributions()
            .returning(|_, _| {
                Some(vec![
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant1"),
                        variant_attachment: None,
                        rollout: 0.0,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant2"),
                        rollout: 0.0,
                        variant_attachment: None,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant3"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant4"),
                        rollout: 0.0,
                        variant_attachment: None,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant5"),
                        rollout: 0.0,
                        variant_attachment: None,
                    },
                    flipt::EvaluationDistribution {
                        rule_id: String::from("1"),
                        variant_key: String::from("variant6"),
                        rollout: 50.0,
                        variant_attachment: None,
                    },
                ])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("bar"), String::from("baz"));

        let variant = variant_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: context.clone(),
            },
        );

        assert!(variant.is_ok());

        let v = variant.unwrap();

        assert_eq!(v.flag_key, String::from("foo"));
        assert!(v.r#match);
        assert_eq!(v.reason, flipt::EvaluationReason::Match);
        assert_eq!(v.variant_key, String::from("variant3"));
        assert_eq!(v.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_boolean_notpresent() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: false,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Boolean,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("some"),
                    operator: String::from("notpresent"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rollouts()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRollout {
                    rollout_type: flipt::RolloutType::Segment,
                    rank: 1,
                    segment: Some(RolloutSegment {
                        value: true,
                        segment_operator: flipt::SegmentOperator::Or,
                        segments: segments.clone(),
                    }),
                    threshold: None,
                }])
            });

        let boolean = boolean_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: HashMap::new(),
            },
        );

        assert!(boolean.is_ok());

        let b = boolean.unwrap();

        assert_eq!(b.flag_key, String::from("foo"));
        assert!(b.enabled);
        assert_eq!(b.reason, flipt::EvaluationReason::Match);
    }

    #[test]
    fn test_boolean_present() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: false,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Boolean,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("some"),
                    operator: String::from("present"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rollouts()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRollout {
                    rollout_type: flipt::RolloutType::Segment,
                    rank: 1,
                    segment: Some(RolloutSegment {
                        value: true,
                        segment_operator: flipt::SegmentOperator::Or,
                        segments: segments.clone(),
                    }),
                    threshold: None,
                }])
            });

        let mut context: HashMap<String, String> = HashMap::new();
        context.insert(String::from("some"), String::from("baz"));

        let boolean = boolean_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context,
            },
        );

        assert!(boolean.is_ok());

        let b = boolean.unwrap();

        assert_eq!(b.flag_key, String::from("foo"));
        assert!(b.enabled);
        assert_eq!(b.reason, flipt::EvaluationReason::Match);
        assert_eq!(b.segment_keys, vec![String::from("segment1")]);
    }

    #[test]
    fn test_boolean_disabled_no_rollouts() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: false,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Boolean,
                default_variant: None,
            })
        });

        mock_store
            .expect_get_evaluation_rollouts()
            .returning(|_, _| Some(vec![]));

        let boolean = boolean_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: HashMap::new(),
            },
        );

        assert!(boolean.is_ok());

        let b = boolean.unwrap();

        assert_eq!(b.flag_key, String::from("foo"));
        assert!(!b.enabled);
        assert_eq!(b.reason, flipt::EvaluationReason::FlagDisabled);
        assert!(b.segment_keys.is_empty());
    }

    #[test]
    fn test_boolean_disabled_unmatched_rollouts() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: false,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Boolean,
                default_variant: None,
            })
        });

        let mut segments: HashMap<String, flipt::EvaluationSegment> = HashMap::new();
        segments.insert(
            String::from("segment1"),
            flipt::EvaluationSegment {
                segment_key: String::from("segment1"),
                match_type: flipt::SegmentMatchType::Any,
                constraints: vec![flipt::EvaluationConstraint {
                    r#type: flipt::ConstraintComparisonType::Boolean,
                    property: String::from("some"),
                    operator: String::from("present"),
                    value: String::from(""),
                    ..Default::default()
                }],
            },
        );

        mock_store
            .expect_get_evaluation_rollouts()
            .returning(move |_, _| {
                Some(vec![flipt::EvaluationRollout {
                    rollout_type: flipt::RolloutType::Segment,
                    rank: 1,
                    segment: Some(RolloutSegment {
                        value: true,
                        segment_operator: flipt::SegmentOperator::Or,
                        segments: segments.clone(),
                    }),
                    threshold: None,
                }])
            });

        let boolean = boolean_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: HashMap::new(),
            },
        );

        assert!(boolean.is_ok());

        let b = boolean.unwrap();

        assert_eq!(b.flag_key, String::from("foo"));
        assert!(!b.enabled);
        assert_eq!(b.reason, flipt::EvaluationReason::Default);
        assert!(b.segment_keys.is_empty());
    }

    #[test]
    fn test_boolean_enabled_no_rollouts() {
        let mut mock_store = MockStore::new();

        mock_store.expect_get_flag().returning(|_, _| {
            Some(flipt::Flag {
                key: String::from("foo"),
                enabled: true,
                description: Some(String::from("foo flag")),
                r#type: flipt::FlagType::Boolean,
                default_variant: None,
            })
        });

        mock_store
            .expect_get_evaluation_rollouts()
            .returning(|_, _| Some(vec![]));

        let boolean = boolean_evaluation(
            &mock_store,
            "default",
            &EvaluationRequest {
                flag_key: String::from("foo"),
                entity_id: String::from("1"),
                context: HashMap::new(),
            },
        );

        assert!(boolean.is_ok());

        let b = boolean.unwrap();

        assert_eq!(b.flag_key, String::from("foo"));
        assert!(b.enabled);
        assert_eq!(b.reason, flipt::EvaluationReason::Default);
        assert!(b.segment_keys.is_empty());
    }

    #[test]
    fn test_evaluator_matches_contraints_with_mixed_types() {
        let eval_context: HashMap<String, String> =
            HashMap::from([("fruit".into(), "apple".into())]);
        let constraints = vec![
            flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::Boolean,
                property: String::from("fruit"),
                operator: String::from("true"),
                value: String::from(""),
                ..Default::default()
            },
            flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::String,
                property: String::from("fruit"),
                operator: String::from("eq"),
                value: String::from("apple"),
                ..Default::default()
            },
        ];
        let result = matches_constraints(
            &eval_context,
            &constraints,
            &flipt::SegmentMatchType::Any,
            "",
        );
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[test]
    fn test_evaluator_matches_constraint_with_unknown_operator() {
        let eval_context: HashMap<String, String> =
            HashMap::from([("fruit".into(), "appleseed".into())]);
        let constraints = vec![flipt::EvaluationConstraint {
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("fruit"),
            operator: String::from("xunknownx"),
            value: String::from("apple"),
            ..Default::default()
        }];
        let result = matches_constraints(
            &eval_context,
            &constraints,
            &flipt::SegmentMatchType::Any,
            "",
        );
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }
    #[test]
    fn test_preparsed_constraint_parity() {
        use flipt::ConstraintComparisonType as T;

        let cases = [
            // (type, operator, constraint_value, context_value, expected)
            (T::String, "isoneof", r#"["a","b"]"#, "a", true),
            (T::String, "isoneof", r#"["a","b"]"#, "c", false),
            (T::String, "isnotoneof", r#"["a","b"]"#, "a", false),
            (T::String, "isnotoneof", r#"["a","b"]"#, "c", true),
            (T::String, "isoneof", "invalid-json", "a", false),
            (T::String, "isnotoneof", "invalid-json", "a", true),
            (T::EntityId, "isoneof", r#"["u1","u2"]"#, "u1", true),
            (T::EntityId, "isnotoneof", "invalid-json", "u1", true),
            (T::Number, "eq", "42", "42", true),
            (T::Number, "eq", "42", "43", false),
            (T::Number, "gt", "10.5", "11", true),
            (T::Number, "eq", "not-a-number", "42", false),
            (T::Number, "isoneof", "[1, 2.5, 3]", "2.5", true),
            (T::Number, "isoneof", "[1, 2.5, 3]", "4", false),
            (T::Number, "isnotoneof", "[1, 2.5, 3]", "2.5", false),
            (T::Number, "isnotoneof", "[1, 2.5, 3]", "4", true),
            (T::Number, "isoneof", "invalid-json", "1", false),
            (T::Number, "isnotoneof", "invalid-json", "1", false),
            (
                T::DateTime,
                "eq",
                "2024-01-01",
                "2024-01-01T00:00:00Z",
                true,
            ),
            (
                T::DateTime,
                "gt",
                "2024-01-01",
                "2024-01-02T00:00:00Z",
                true,
            ),
            (
                T::DateTime,
                "lt",
                "2024-01-01",
                "2024-01-02T00:00:00Z",
                false,
            ),
            (
                T::DateTime,
                "eq",
                "not-a-date",
                "2024-01-01T00:00:00Z",
                false,
            ),
        ];

        for (ctype, operator, value, ctx_val, expected) in cases {
            let preparsed = flipt::EvaluationConstraint::new(
                ctype.clone(),
                "prop".to_string(),
                operator.to_string(),
                value.to_string(),
            );
            let unparsed = flipt::EvaluationConstraint {
                r#type: ctype.clone(),
                property: "prop".to_string(),
                operator: operator.to_string(),
                value: value.to_string(),
                parsed: flipt::ParsedValue::None,
            };

            let eval_context = HashMap::from([("prop".to_string(), ctx_val.to_string())]);
            let entity_id = if ctype == T::EntityId { ctx_val } else { "" };

            let got_preparsed = matches_constraints(
                &eval_context,
                &vec![preparsed],
                &flipt::SegmentMatchType::All,
                entity_id,
            )
            .unwrap();
            let got_unparsed = matches_constraints(
                &eval_context,
                &vec![unparsed],
                &flipt::SegmentMatchType::All,
                entity_id,
            )
            .unwrap();

            assert_eq!(
                got_preparsed, expected,
                "preparsed mismatch for ({ctype:?}, {operator}, {value}, {ctx_val})"
            );
            assert_eq!(
                got_preparsed, got_unparsed,
                "parity mismatch for ({ctype:?}, {operator}, {value}, {ctx_val})"
            );
        }
    }

    #[test]
    fn crc32_hash_parts_matches_concat() {
        for (a, b) in [("flag", "entity"), ("", ""), ("é", "日本"), ("ab", "c")] {
            assert_eq!(
                crc32_hash_parts(a, b),
                crc32fast::hash(format!("{a}{b}").as_bytes())
            );
        }
    }
}
