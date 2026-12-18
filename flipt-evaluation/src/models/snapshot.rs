use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;

use crate::models::{flipt, source};

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub namespace: Namespace,
}

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
pub struct Namespace {
    pub key: String,
    pub flags: HashMap<String, flipt::Flag>,
    pub eval_rules: HashMap<String, Vec<flipt::EvaluationRule>>,
    pub eval_rollouts: HashMap<String, Vec<flipt::EvaluationRollout>>,
    pub eval_distributions: HashMap<String, Vec<flipt::EvaluationDistribution>>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self::empty("default")
    }
}

impl Snapshot {
    pub fn empty(namespace: &str) -> Snapshot {
        Self {
            version: 1,
            namespace: Namespace {
                key: namespace.to_string(),
                flags: HashMap::new(),
                eval_rules: HashMap::new(),
                eval_rollouts: HashMap::new(),
                eval_distributions: HashMap::new(),
            },
        }
    }

    pub fn build(doc: source::Document) -> Snapshot {
        let mut flags: HashMap<String, flipt::Flag> = HashMap::new();
        let mut eval_rules: HashMap<String, Vec<flipt::EvaluationRule>> = HashMap::new();
        let mut eval_rollouts: HashMap<String, Vec<flipt::EvaluationRollout>> = HashMap::new();
        let mut eval_dists: HashMap<String, Vec<flipt::EvaluationDistribution>> = HashMap::new();

        for flag in doc.flags {
            let f = flipt::Flag {
                key: flag.key.clone(),
                enabled: flag.enabled,
                description: flag.description,
                r#type: flag.r#type.unwrap_or(flipt::FlagType::Variant),
                default_variant: flag.default_variant.map(|v| flipt::Variant {
                    id: v.id,
                    key: v.key,
                    attachment: v.attachment,
                }),
            };

            flags.insert(f.key.clone(), f);

            // Flag Rules
            let mut eval_rules_collection: Vec<flipt::EvaluationRule> = Vec::new();

            let flag_rules = flag.rules.unwrap_or(vec![]);

            for (idx, rule) in flag_rules.into_iter().enumerate() {
                let index = idx + 1;
                let rule_id = format!("{}-{}", flag.key, index);
                let mut eval_rule = flipt::EvaluationRule {
                    id: rule_id.clone(),
                    rank: index,
                    flag_key: flag.key.clone(),
                    segments: HashMap::new(),
                    segment_operator: rule.segment_operator,
                };

                if let Some(rule_segments) = rule.segments {
                    for rule_segment in rule_segments {
                        let mut eval_constraints: Vec<flipt::EvaluationConstraint> = Vec::new();
                        for constraint in rule_segment.constraints {
                            eval_constraints.push(flipt::EvaluationConstraint::new(
                                constraint.r#type,
                                constraint.property,
                                constraint.operator,
                                constraint.value,
                            ));
                        }

                        eval_rule.segments.insert(
                            rule_segment.key.clone(),
                            flipt::EvaluationSegment {
                                segment_key: rule_segment.key,
                                match_type: rule_segment.match_type,
                                constraints: eval_constraints,
                            },
                        );
                    }
                }

                let mut evaluation_distributions: Vec<flipt::EvaluationDistribution> = Vec::new();

                for distribution in rule.distributions {
                    evaluation_distributions.push(flipt::EvaluationDistribution {
                        rule_id: rule_id.clone(),
                        variant_key: distribution.variant_key,
                        variant_attachment: distribution.variant_attachment,
                        rollout: distribution.rollout,
                    })
                }

                eval_dists.insert(rule_id.clone(), evaluation_distributions);

                eval_rules_collection.push(eval_rule);
            }

            eval_rules.insert(flag.key.clone(), eval_rules_collection);

            // Flag Rollouts
            let mut eval_rollout_collection: Vec<flipt::EvaluationRollout> = Vec::new();
            let mut rollout_idx = 0;

            let flag_rollouts = flag.rollouts.unwrap_or(vec![]);

            for rollout in flag_rollouts {
                rollout_idx += 1;

                let mut evaluation_rollout: flipt::EvaluationRollout = flipt::EvaluationRollout {
                    rank: rollout_idx,
                    rollout_type: flipt::RolloutType::Unknown,
                    segment: None,
                    threshold: None,
                };

                evaluation_rollout.rank = rollout_idx;

                if let Some(threshold) = rollout.threshold {
                    evaluation_rollout.threshold = Some(flipt::RolloutThreshold {
                        percentage: threshold.percentage,
                        value: threshold.value,
                    });

                    evaluation_rollout.rollout_type = flipt::RolloutType::Threshold;
                } else if let Some(segment_rule) = rollout.segment {
                    let mut evaluation_rollout_segments: HashMap<String, flipt::EvaluationSegment> =
                        HashMap::new();

                    for segment in segment_rule.segments {
                        let mut constraints: Vec<flipt::EvaluationConstraint> = Vec::new();
                        for constraint in segment.constraints {
                            constraints.push(flipt::EvaluationConstraint::new(
                                constraint.r#type,
                                constraint.property,
                                constraint.operator,
                                constraint.value,
                            ));
                        }

                        evaluation_rollout_segments.insert(
                            segment.key.clone(),
                            flipt::EvaluationSegment {
                                segment_key: segment.key,
                                match_type: segment.match_type.clone(),
                                constraints,
                            },
                        );
                    }

                    evaluation_rollout.rollout_type = flipt::RolloutType::Segment;
                    evaluation_rollout.segment = Some(flipt::RolloutSegment {
                        value: segment_rule.value,
                        segment_operator: segment_rule
                            .segment_operator
                            .unwrap_or(flipt::SegmentOperator::Or),
                        segments: evaluation_rollout_segments,
                    });
                }

                eval_rollout_collection.push(evaluation_rollout);
            }

            eval_rollouts.insert(flag.key.clone(), eval_rollout_collection);
        }

        Self {
            version: 1,
            namespace: Namespace {
                key: doc.namespace.key.clone(),
                flags,
                eval_rules,
                eval_rollouts,
                eval_distributions: eval_dists,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_build_preparses_constraints() {
        let doc = source::Document {
            namespace: source::Namespace {
                key: "default".to_string(),
                name: None,
            },
            flags: vec![source::Flag {
                key: "flag1".to_string(),
                name: "flag1".to_string(),
                enabled: true,
                r#type: Some(flipt::FlagType::Variant),
                description: None,
                default_variant: None,
                rules: Some(vec![source::Rule {
                    segments: Some(vec![source::Segment {
                        key: "seg1".to_string(),
                        match_type: flipt::SegmentMatchType::All,
                        constraints: vec![
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::Number,
                                property: "age".to_string(),
                                operator: "eq".to_string(),
                                value: "42".to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::Number,
                                property: "age".to_string(),
                                operator: "eq".to_string(),
                                value: "not-a-number".to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::Number,
                                property: "tier".to_string(),
                                operator: "isoneof".to_string(),
                                value: "[1, 2]".to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::Number,
                                property: "tier".to_string(),
                                operator: "isoneof".to_string(),
                                value: "bad-json".to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::String,
                                property: "env".to_string(),
                                operator: "isoneof".to_string(),
                                value: r#"["a","b"]"#.to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::String,
                                property: "env".to_string(),
                                operator: "isnotoneof".to_string(),
                                value: "bad-json".to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::DateTime,
                                property: "created".to_string(),
                                operator: "gt".to_string(),
                                value: "2024-01-01".to_string(),
                            },
                            source::SegmentConstraint {
                                r#type: flipt::ConstraintComparisonType::DateTime,
                                property: "created".to_string(),
                                operator: "gt".to_string(),
                                value: "not-a-date".to_string(),
                            },
                        ],
                    }]),
                    segment_operator: flipt::SegmentOperator::Or,
                    distributions: vec![],
                }]),
                rollouts: None,
            }],
        };

        let snapshot = Snapshot::build(doc);
        let constraints = &snapshot.namespace.eval_rules["flag1"][0].segments["seg1"].constraints;

        assert_eq!(
            constraints[0].parsed,
            flipt::ParsedValue::Number(Some(42.0))
        );
        assert_eq!(constraints[1].parsed, flipt::ParsedValue::Number(None));
        assert_eq!(
            constraints[2].parsed,
            flipt::ParsedValue::Numbers(Some(vec![1.0, 2.0]))
        );
        assert_eq!(constraints[3].parsed, flipt::ParsedValue::Numbers(None));
        assert_eq!(
            constraints[4].parsed,
            flipt::ParsedValue::Strings(Some(vec!["a".to_string(), "b".to_string()]))
        );
        assert_eq!(constraints[5].parsed, flipt::ParsedValue::Strings(None));
        assert_eq!(
            constraints[6].parsed,
            flipt::ParsedValue::DateTime(Some(1704067200))
        );
        assert_eq!(constraints[7].parsed, flipt::ParsedValue::DateTime(None));
    }
}
