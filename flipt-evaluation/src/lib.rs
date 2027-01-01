use chrono::{DateTime, NaiveDate, Utc};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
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
            flipt::ConstraintComparisonType::Semver => {
                matches_semver(constraint, &value).unwrap_or(false)
            }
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
        "isoneof" => oneof_string(v, value),
        "isnotoneof" => !oneof_string(v, value),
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
            return oneof_number(v_number, &evaluation_constraint.value);
        }
        "isnotoneof" => {
            return match oneof_number(v_number, &evaluation_constraint.value) {
                Ok(v) => Ok(!v),
                Err(err) => Err(err),
            }
        }
        _ => {}
    }

    let value_number = match evaluation_constraint.value.parse::<f64>() {
        Ok(v) => v,
        Err(err) => Err(Error::InvalidRequest(format!(
            "error parsing number {}: {}",
            evaluation_constraint.value, err
        )))?,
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
fn parse_datetime(v: &str) -> Result<i64, chrono::ParseError> {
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

    let value = match parse_datetime(&evaluation_constraint.value) {
        Ok(t) => t,
        Err(e) => Err(Error::InvalidRequest(format!(
            "error parsing time {}: {}",
            &evaluation_constraint.value, e
        )))?,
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

fn parse_semver(v: &str) -> Result<Version, semver::Error> {
    Version::parse(v.trim())
}

fn oneof_semver(v: &Version, values: &str) -> Result<bool, Error> {
    let list: Vec<String> = serde_json::from_str(values)
        .map_err(|err| Error::InvalidRequest(format!("error parsing semvers {values}: {err}")))?;

    for val in list {
        let target = parse_semver(&val)
            .map_err(|err| Error::InvalidRequest(format!("error parsing semver {val}: {err}")))?;
        if v.cmp_precedence(&target) == Ordering::Equal {
            return Ok(true);
        }
    }

    Ok(false)
}

fn matches_semver(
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

    let v_semver = parse_semver(v)
        .map_err(|err| Error::InvalidRequest(format!("error parsing semver {v}: {err}")))?;

    match operator {
        "isoneof" => {
            return oneof_semver(&v_semver, &evaluation_constraint.value);
        }
        "isnotoneof" => {
            return oneof_semver(&v_semver, &evaluation_constraint.value).map(|matched| !matched);
        }
        _ => {}
    }

    let value_semver = parse_semver(&evaluation_constraint.value).map_err(|err| {
        Error::InvalidRequest(format!(
            "error parsing semver {}: {}",
            evaluation_constraint.value, err
        ))
    })?;

    match operator {
        "eq" => Ok(v_semver.cmp_precedence(&value_semver) == Ordering::Equal),
        "neq" => Ok(v_semver.cmp_precedence(&value_semver) != Ordering::Equal),
        "lt" => Ok(v_semver.cmp_precedence(&value_semver) == Ordering::Less),
        "lte" => Ok(v_semver.cmp_precedence(&value_semver) != Ordering::Greater),
        "gt" => Ok(v_semver.cmp_precedence(&value_semver) == Ordering::Greater),
        "gte" => Ok(v_semver.cmp_precedence(&value_semver) != Ordering::Less),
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

        let (np, p) = (
            constraint(T::Semver, "notpresent", ""),
            constraint(T::Semver, "present", ""),
        );
        assert!(matches_semver(&np, " ").unwrap());
        assert!(!matches_semver(&p, " ").unwrap());
    }

    macro_rules! matches_semver_tests {
        ($($name:ident: $value:expr,)*) => {
        $(
            #[test]
            fn $name() {
                let (first, second, expected) = $value;
                assert_eq!(expected, matches_semver(first, second).unwrap());
            }
        )*
        }
    }

    matches_semver_tests! {
        semver_present: (&constraint(flipt::ConstraintComparisonType::Semver, "present", ""), "1.0.0", true),
        semver_present_empty: (&constraint(flipt::ConstraintComparisonType::Semver, "present", ""), "", false),
        semver_notpresent_empty: (&constraint(flipt::ConstraintComparisonType::Semver, "notpresent", ""), "", true),
        semver_notpresent_value: (&constraint(flipt::ConstraintComparisonType::Semver, "notpresent", ""), "1.0.0", false),
        semver_empty_context_value: (&constraint(flipt::ConstraintComparisonType::Semver, "eq", "1.0.0"), "", false),
        semver_unknown_operator: (&constraint(flipt::ConstraintComparisonType::Semver, "unknown", "1.0.0"), "1.0.0", false),
        semver_eq_exact: (&constraint(flipt::ConstraintComparisonType::Semver, "eq", "1.2.3"), "1.2.3", true),
        semver_eq_build_metadata_ignored: (&constraint(flipt::ConstraintComparisonType::Semver, "eq", "1.2.3+build1"), "1.2.3+build2", true),
        semver_eq_false: (&constraint(flipt::ConstraintComparisonType::Semver, "eq", "1.2.3"), "1.2.4", false),
        semver_neq: (&constraint(flipt::ConstraintComparisonType::Semver, "neq", "1.2.3"), "1.2.4", true),
        semver_neq_false: (&constraint(flipt::ConstraintComparisonType::Semver, "neq", "1.2.3"), "1.2.3", false),
        semver_lt_patch: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "1.2.3"), "1.2.2", true),
        semver_lt_minor: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "1.3.0"), "1.2.9", true),
        semver_lt_major: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "2.0.0"), "1.9.9", true),
        semver_lt_prerelease_to_release: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "1.0.0"), "1.0.0-alpha", true),
        semver_lt_prerelease_alpha_to_beta: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "1.0.0-beta"), "1.0.0-alpha", true),
        semver_lt_prerelease_numeric: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "1.0.0-alpha.2"), "1.0.0-alpha.1", true),
        semver_lt_equal_false: (&constraint(flipt::ConstraintComparisonType::Semver, "lt", "1.2.3"), "1.2.3", false),
        semver_lte_less: (&constraint(flipt::ConstraintComparisonType::Semver, "lte", "1.2.3"), "1.2.2", true),
        semver_lte_equal: (&constraint(flipt::ConstraintComparisonType::Semver, "lte", "1.2.3"), "1.2.3", true),
        semver_lte_greater_false: (&constraint(flipt::ConstraintComparisonType::Semver, "lte", "1.2.3"), "1.2.4", false),
        semver_gt_patch: (&constraint(flipt::ConstraintComparisonType::Semver, "gt", "1.2.3"), "1.2.4", true),
        semver_gt_release_over_prerelease: (&constraint(flipt::ConstraintComparisonType::Semver, "gt", "1.0.0-rc.1"), "1.0.0", true),
        semver_gt_equal_false: (&constraint(flipt::ConstraintComparisonType::Semver, "gt", "1.2.3"), "1.2.3", false),
        semver_gte_greater: (&constraint(flipt::ConstraintComparisonType::Semver, "gte", "1.2.3"), "1.2.4", true),
        semver_gte_equal: (&constraint(flipt::ConstraintComparisonType::Semver, "gte", "1.2.3"), "1.2.3", true),
        semver_gte_less_false: (&constraint(flipt::ConstraintComparisonType::Semver, "gte", "1.2.3"), "1.2.2", false),
        semver_isoneof_match: (&constraint(flipt::ConstraintComparisonType::Semver, "isoneof", r#"["1.0.0", "1.2.3", "2.0.0"]"#), "1.2.3+build1", true),
        semver_isoneof_absent: (&constraint(flipt::ConstraintComparisonType::Semver, "isoneof", r#"["1.0.0", "2.0.0"]"#), "1.2.3", false),
        semver_isnotoneof_match: (&constraint(flipt::ConstraintComparisonType::Semver, "isnotoneof", r#"["1.0.0", "2.0.0"]"#), "1.2.3", true),
        semver_isnotoneof_absent: (&constraint(flipt::ConstraintComparisonType::Semver, "isnotoneof", r#"["1.0.0", "1.2.3"]"#), "1.2.3", false),
    }

    #[test]
    fn test_matches_semver_failure() {
        use flipt::ConstraintComparisonType as T;

        assert!(matches_semver(&constraint(T::Semver, "eq", "invalid-semver"), "1.0.0").is_err());
        assert!(matches_semver(&constraint(T::Semver, "eq", "1.0.0"), "invalid-semver").is_err());

        // strict SemVer 2.0.0: no "v" prefix, partial versions or leading zeros
        for v in ["v1.2.3", "1.2", "1", "01.2.3"] {
            assert!(matches_semver(&constraint(T::Semver, "eq", "1.2.3"), v).is_err());
            assert!(matches_semver(&constraint(T::Semver, "eq", v), "1.2.3").is_err());
        }
        assert!(matches_semver(
            &constraint(T::Semver, "isoneof", r#"["invalid json"#),
            "1.2.3"
        )
        .is_err());
        assert!(matches_semver(
            &constraint(T::Semver, "isoneof", r#"["1.0.0", "not-a-semver"]"#),
            "1.2.3"
        )
        .is_err());
        assert!(matches_semver(
            &constraint(T::Semver, "isnotoneof", r#"["not-a-semver"]"#),
            "1.2.3"
        )
        .is_err());
    }

    #[test]
    fn test_matches_constraints_semver() {
        let mut context = HashMap::new();
        context.insert("version".to_string(), "1.2.3".to_string());

        let constraints = vec![flipt::EvaluationConstraint {
            r#type: flipt::ConstraintComparisonType::Semver,
            property: "version".to_string(),
            operator: "gte".to_string(),
            value: "1.2.0".to_string(),
        }];

        assert!(matches_constraints(
            &context,
            &constraints,
            &flipt::SegmentMatchType::All,
            "entity-1",
        )
        .unwrap());

        context.insert("version".to_string(), "1.1.9".to_string());
        assert!(!matches_constraints(
            &context,
            &constraints,
            &flipt::SegmentMatchType::All,
            "entity-1",
        )
        .unwrap());
    }

    matches_string_tests! {
        string_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("eq"),
            value: String::from("number"),
        }, "number", true),
        string_neq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("neq"),
            value: String::from("number"),
        }, "num", true),
        string_prefix: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("prefix"),
            value: String::from("num"),
        }, "number", true),
        string_suffix: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("suffix"),
            value: String::from("ber"),
        }, "number", true),
        string_isoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from(r#"["1", "2"]"#),
        }, "2", true),
        string_isoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from(r#"["1", "2"]"#),
        }, "3", false),
        string_isnotoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from(r#"["1", "2"]"#),
        }, "2", false),
        string_isnotoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from(r#"["1", "2"]"#),
        }, "3", true),
        string_contains: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("contains"),
            value: String::from("num"),
        }, "number", true),
        string_contains_false: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("contains"),
            value: String::from("num"),
        }, "x", false),
        string_notcontains: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("notcontains"),
            value: String::from("num"),
        }, "x", true),
        string_notcontains_false: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::String,
            property: String::from("number"),
            operator: String::from("notcontains"),
            value: String::from("num"),
        }, "number", false),

    }

    matches_datetime_tests! {
        datetime_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("eq"),
            value: String::from("2006-01-02T15:04:05Z"),
        }, "2006-01-02T15:04:05Z", true),
        datetime_neq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("neq"),
            value: String::from("2006-01-02T15:04:05Z"),
        }, "2006-01-02T15:03:05Z", true),
        datetime_lt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("lt"),
            value: String::from("2006-01-02T15:04:05Z"),
        }, "2006-01-02T14:03:05Z", true),
        datetime_gt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("gt"),
            value: String::from("2006-01-02T15:04:05Z"),
        }, "2006-01-02T16:03:05Z", true),
        datetime_lte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("lte"),
            value: String::from("2006-01-02T15:04:05Z"),
        }, "2006-01-02T15:04:05Z", true),
        datetime_gte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("gte"),
            value: String::from("2006-01-02T15:04:05Z"),
        }, "2006-01-02T16:03:05Z", true),
        datetime_date_only_value_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("eq"),
            value: String::from("2006-01-02"),
        }, "2006-01-02T00:00:00Z", true),
        datetime_date_only_value_gt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("gt"),
            value: String::from("2006-01-02"),
        }, "2006-01-02T15:04:05Z", true),
        datetime_date_only_context_lt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("lt"),
            value: String::from("2006-01-03T00:00:00Z"),
        }, "2006-01-02", true),
        datetime_date_only_both_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::DateTime,
            property: String::from("date"),
            operator: String::from("eq"),
            value: String::from("2006-01-02"),
        }, "2006-01-02", true),

    }

    matches_number_tests! {
        number_eq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("eq"),
            value: String::from("1"),
        }, "1", true),
        number_neq: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("neq"),
            value: String::from("1"),
        }, "0", true),
        number_lt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("lt"),
            value: String::from("4"),
        }, "3", true),
        number_gt: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("gt"),
            value: String::from("3"),
        }, "4", true),
        number_lte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("date"),
            operator: String::from("lte"),
            value: String::from("3"),
        }, "3", true),
        number_gte: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("date"),
            operator: String::from("gte"),
            value: String::from("3"),
        }, "4", true),
        number_isoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from("[1, 2]"),
        }, "2", true),
        number_isoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isoneof"),
            value: String::from("[1, 2]"),
        }, "3", false),
        number_isnotoneof_exists: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from("[1, 2]"),
        }, "2", false),
        number_isnotoneof_absent: (&flipt::EvaluationConstraint{
            r#type: flipt::ConstraintComparisonType::Number,
            property: String::from("number"),
            operator: String::from("isnotoneof"),
            value: String::from("[1, 2]"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
                    },
                    flipt::EvaluationConstraint {
                        r#type: flipt::ConstraintComparisonType::String,
                        property: String::from("foo"),
                        operator: String::from("eq"),
                        value: String::from("bar"),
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
            },
            flipt::EvaluationConstraint {
                r#type: flipt::ConstraintComparisonType::String,
                property: String::from("fruit"),
                operator: String::from("eq"),
                value: String::from("apple"),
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
    fn crc32_hash_parts_matches_concat() {
        for (a, b) in [("flag", "entity"), ("", ""), ("é", "日本"), ("ab", "c")] {
            assert_eq!(
                crc32_hash_parts(a, b),
                crc32fast::hash(format!("{a}{b}").as_bytes())
            );
        }
    }
}
