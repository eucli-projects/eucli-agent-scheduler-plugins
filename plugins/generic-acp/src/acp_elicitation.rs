use std::collections::{BTreeMap, BTreeSet};

use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction, ElicitationContentValue, ElicitationMode, ElicitationPropertySchema,
    MultiSelectItems,
};
use serde_json::Value;

use crate::protocol::{WireElicitationField, WireElicitationFieldOption};

#[derive(Debug, Clone)]
pub struct MappedElicitation {
    pub title: String,
    pub description: Option<String>,
    pub fields: Vec<WireElicitationField>,
    pub integer_fields: BTreeSet<String>,
}

pub fn map_elicitation_request(
    request: &CreateElicitationRequest,
) -> Result<MappedElicitation, String> {
    let ElicitationMode::Form(form) = &request.mode else {
        return Err("only form-mode elicitation is supported by generic-acp".to_string());
    };
    let schema = &form.requested_schema;
    let required_set: BTreeSet<&str> = schema
        .required
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(String::as_str)
        .collect();

    let title = schema
        .title
        .clone()
        .unwrap_or_else(|| request.message.clone());
    let description = match (&schema.title, &schema.description) {
        (Some(_), Some(desc)) if desc != &request.message && !request.message.trim().is_empty() => {
            Some(format!("{} — {desc}", request.message))
        }
        (Some(_), None) if !request.message.trim().is_empty() => Some(request.message.clone()),
        (_, desc) => desc.clone(),
    };

    let mut fields = Vec::with_capacity(schema.properties.len());
    let mut integer_fields = BTreeSet::new();

    for (id, prop) in &schema.properties {
        let required = required_set.contains(id.as_str());
        let field = map_property_field(id, prop, required, &mut integer_fields);
        fields.push(field);
    }

    Ok(MappedElicitation {
        title,
        description,
        fields,
        integer_fields,
    })
}

fn map_property_field(
    id: &str,
    prop: &ElicitationPropertySchema,
    required: bool,
    integer_fields: &mut BTreeSet<String>,
) -> WireElicitationField {
    match prop {
        ElicitationPropertySchema::String(s) => {
            let (kind, options) = if let Some(titled) = &s.one_of
                && !titled.is_empty()
            {
                (
                    "select",
                    titled
                        .iter()
                        .map(|opt| WireElicitationFieldOption {
                            value: opt.value.clone(),
                            label: opt.title.clone(),
                            description: opt.description.clone(),
                        })
                        .collect(),
                )
            } else if let Some(vals) = &s.enum_values
                && !vals.is_empty()
            {
                (
                    "select",
                    vals.iter()
                        .map(|val| WireElicitationFieldOption {
                            value: val.clone(),
                            label: val.clone(),
                            description: None,
                        })
                        .collect(),
                )
            } else {
                ("text", Vec::new())
            };
            WireElicitationField {
                id: id.to_string(),
                label: s.title.clone().unwrap_or_else(|| id.to_string()),
                description: s.description.clone(),
                kind: kind.to_string(),
                required,
                default_value: s.default.clone().map(Value::String),
                options,
            }
        }
        ElicitationPropertySchema::Number(n) => WireElicitationField {
            id: id.to_string(),
            label: n.title.clone().unwrap_or_else(|| id.to_string()),
            description: n.description.clone(),
            kind: "number".into(),
            required,
            default_value: n
                .default
                .and_then(|v| serde_json::Number::from_f64(v).map(Value::Number)),
            options: Vec::new(),
        },
        ElicitationPropertySchema::Integer(i) => {
            integer_fields.insert(id.to_string());
            WireElicitationField {
                id: id.to_string(),
                label: i.title.clone().unwrap_or_else(|| id.to_string()),
                description: i.description.clone(),
                kind: "number".into(),
                required,
                default_value: i.default.map(|v| Value::Number(v.into())),
                options: Vec::new(),
            }
        }
        ElicitationPropertySchema::Boolean(b) => WireElicitationField {
            id: id.to_string(),
            label: b.title.clone().unwrap_or_else(|| id.to_string()),
            description: b.description.clone(),
            kind: "boolean".into(),
            required,
            default_value: b.default.map(Value::Bool),
            options: Vec::new(),
        },
        ElicitationPropertySchema::Array(arr) => {
            let options = match &arr.items {
                MultiSelectItems::String(items) => items
                    .values
                    .iter()
                    .map(|val| WireElicitationFieldOption {
                        value: val.clone(),
                        label: val.clone(),
                        description: None,
                    })
                    .collect(),
                MultiSelectItems::Titled(items) => items
                    .options
                    .iter()
                    .map(|opt| WireElicitationFieldOption {
                        value: opt.value.clone(),
                        label: opt.title.clone(),
                        description: opt.description.clone(),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            WireElicitationField {
                id: id.to_string(),
                label: arr.title.clone().unwrap_or_else(|| id.to_string()),
                description: arr.description.clone(),
                kind: "multi_select".into(),
                required,
                default_value: arr
                    .default
                    .clone()
                    .map(|vals| Value::Array(vals.into_iter().map(Value::String).collect())),
                options,
            }
        }
        _ => WireElicitationField {
            id: id.to_string(),
            label: id.to_string(),
            description: None,
            kind: "text".into(),
            required,
            default_value: None,
            options: Vec::new(),
        },
    }
}

pub fn build_elicitation_response(
    status: &str,
    answers: &BTreeMap<String, Value>,
    integer_fields: &BTreeSet<String>,
) -> Result<CreateElicitationResponse, String> {
    match status {
        "submitted" => {
            let mut content = BTreeMap::new();
            for (key, value) in answers {
                let typed = convert_elicitation_value(key, value, integer_fields.contains(key))?;
                content.insert(key.clone(), typed);
            }
            Ok(CreateElicitationResponse::new(
                ElicitationAcceptAction::new().content(content),
            ))
        }
        "cancelled" => Ok(CreateElicitationResponse::new(ElicitationAction::Cancel)),
        "declined" => Ok(CreateElicitationResponse::new(ElicitationAction::Decline)),
        other => Err(format!(
            "unsupported elicitation response status '{other}' (expected submitted|cancelled|declined)"
        )),
    }
}

fn convert_elicitation_value(
    key: &str,
    value: &Value,
    prefer_integer: bool,
) -> Result<ElicitationContentValue, String> {
    match value {
        Value::String(s) => Ok(ElicitationContentValue::String(s.clone())),
        Value::Bool(b) => Ok(ElicitationContentValue::Boolean(*b)),
        Value::Number(n) => {
            if prefer_integer {
                if let Some(i) = n.as_i64() {
                    return Ok(ElicitationContentValue::Integer(i));
                }
                if let Some(f) = n.as_f64()
                    && f.fract() == 0.0
                {
                    return Ok(ElicitationContentValue::Integer(f as i64));
                }
                return Err(format!("elicitation field '{key}' expects an integer"));
            }
            if let Some(i) = n.as_i64() {
                Ok(ElicitationContentValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(ElicitationContentValue::Number(f))
            } else {
                Err(format!("elicitation field '{key}' has out-of-range number"))
            }
        }
        Value::Array(items) => {
            let mut strings = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!(
                        "elicitation field '{key}' array elements must be strings"
                    ));
                };
                strings.push(s.to_string());
            }
            Ok(ElicitationContentValue::StringArray(strings))
        }
        other => Err(format!(
            "unsupported elicitation answer value for '{key}': {other}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        BooleanPropertySchema, ElicitationFormMode, ElicitationSchema, ElicitationSessionScope,
        EnumOption, IntegerPropertySchema, MultiSelectPropertySchema, StringPropertySchema,
    };
    use serde_json::json;

    #[test]
    fn maps_elicitation_form_and_builds_typed_response() {
        let schema = ElicitationSchema::new()
            .title("Deployment Settings")
            .property(
                "env",
                StringPropertySchema::new()
                    .title("Environment")
                    .one_of(vec![
                        EnumOption::new("staging", "Staging"),
                        EnumOption::new("prod", "Production"),
                    ]),
                true,
            )
            .property(
                "replicas",
                IntegerPropertySchema::new().title("Replicas"),
                true,
            )
            .property(
                "dry_run",
                BooleanPropertySchema::new().default_value(true),
                false,
            )
            .property(
                "regions",
                MultiSelectPropertySchema::new(vec!["us-east".into(), "eu-west".into()]),
                false,
            );
        let req = CreateElicitationRequest::new(
            ElicitationFormMode::new(ElicitationSessionScope::new("s1"), schema),
            "Configure deployment",
        );

        let mapped = map_elicitation_request(&req).unwrap();
        assert_eq!(mapped.title, "Deployment Settings");
        assert!(mapped.integer_fields.contains("replicas"));
        assert_eq!(mapped.fields.len(), 4);

        let answers = BTreeMap::from([
            ("env".into(), json!("staging")),
            ("replicas".into(), json!(3)),
            ("dry_run".into(), json!(false)),
            ("regions".into(), json!(["us-east"])),
        ]);
        let resp =
            build_elicitation_response("submitted", &answers, &mapped.integer_fields).unwrap();
        assert!(matches!(resp.action, ElicitationAction::Accept(_)));

        let cancelled =
            build_elicitation_response("cancelled", &BTreeMap::new(), &mapped.integer_fields)
                .unwrap();
        assert!(matches!(cancelled.action, ElicitationAction::Cancel));
    }
}
