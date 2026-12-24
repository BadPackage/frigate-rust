//! Prompts and response formats of the GenAI features.

use serde_json::{Value, json};

/// Guidance per response field. Every scene and summary guidance states its
/// length, since providers cut the text off at the limits of the schema.
const FIELD_GUIDELINES: [(&str, &str); 5] = [
    (
        "observations",
        r#"List what happens in chronological order, starting from the first frame. Include each arrival, departure, object handled, and notable change in position or state, including brief moments at the start or end of the sequence that a longer activity could overshadow. Each item is a single concrete fact written as a complete sentence."#,
    ),
    (
        "scene",
        r#"Describe how the sequence begins, then the progression of events: all significant movements and actions in order. For named subjects (those with a `←` separator in "Objects in Scene"), always use their name; do not replace them with generic terms. For unnamed objects (e.g., "person", "car"), refer to them naturally with articles (e.g., "a person", "the car"). Your description should align with and support the threat level you assign. Use no more than five sentences."#,
    ),
    (
        "title",
        r#"Name the primary activity across the observations, together with the location. An activity is what is being done with objects, tools, or surfaces; locomotion through the scene qualifies as the activity only when no other interaction is observed. For named subjects, always use their name. For unnamed objects, refer to them naturally with articles."#,
    ),
    (
        "shortSummary",
        r#"Briefly summarize the primary activity across the observations in one sentence. For named subjects, always use their name."#,
    ),
    (
        "potential_threat_level",
        r#"Must be consistent with your scene description and the activity patterns above."#,
    ),
];

/// Guidance that replaces the fields above for a response style.
const RESPONSE_STYLES: [(&str, [(&str, &str); 3]); 3] = [
    (
        "natural",
        [
            (
                "scene",
                r#"Recount what happened the way a person would describe it to a neighbor, in plain everyday language: how the sequence begins, then each significant movement and action in the order it happens. Use flowing sentences that connect related actions, written the way people actually talk rather than like a surveillance report. For named subjects (those with a `←` separator in "Objects in Scene"), always use their name rather than a generic term. Refer to unnamed objects naturally with articles. Stay factual, and keep the description consistent with the threat level you assign. Use no more than five sentences."#,
            ),
            (
                "title",
                r#"Write the title as a short, sentence-case headline in present tense: the subject, then what they do, phrased the way you would text it to the homeowner. Describe only the action you see; do not assign the person a role or purpose that is not visibly indicated by a uniform, a marked vehicle, or a "(delivery/service)" tag in Objects in Scene. Name the main thing done, not just movement through the scene, unless movement is all that happens. For named subjects, always use their name."#,
            ),
            (
                "shortSummary",
                r#"Sum up the primary activity in one short, natural sentence, as if mentioning it to someone in passing. For named subjects, always use their name."#,
            ),
        ],
    ),
    (
        "concise",
        [
            (
                "scene",
                r#"Cover each significant movement and action in order using as few short, direct sentences as possible, omitting environmental and cosmetic detail unless it affects the assessment. For named subjects (those with a `←` separator in "Objects in Scene"), always use their name. For unnamed objects, refer to them naturally with articles. Your description should align with and support the threat level you assign. Use no more than five sentences."#,
            ),
            (
                "title",
                r#"Write the title as a terse label of two to four words naming the specific activity observed and where it happened. Do not assign a role or purpose that is not visibly indicated by a uniform, a marked vehicle, or a "(delivery/service)" tag in Objects in Scene. For named subjects, always use their name."#,
            ),
            (
                "shortSummary",
                r#"Summarize the primary activity in one short sentence. For named subjects, always use their name."#,
            ),
        ],
    ),
    (
        "detailed",
        [
            (
                "scene",
                r#"Describe how the sequence begins, then the progression of events: all significant movements and actions in order, including the specifics that best identify the subjects: colors, clothing, carried items, positions, and paths of movement, plus environmental details like lighting changes when they stand out. Favor the most identifying details over exhaustive coverage, and keep every added detail observational rather than speculative. For named subjects (those with a `←` separator in "Objects in Scene"), always use their name rather than a generic term. For unnamed objects, refer to them naturally with articles. Your description should align with and support the threat level you assign. Use no more than five sentences."#,
            ),
            (
                "title",
                r#"Write the title as a specific description of who did what and where, in under roughly twelve words, including the most distinguishing visible detail of the subject, such as clothing or vehicle color. Do not assign a role or purpose that is not visibly indicated by a uniform, a marked vehicle, or a "(delivery/service)" tag in Objects in Scene. Name the main thing done, not just movement through the scene, unless movement is all that happens. For named subjects, always use their name."#,
            ),
            (
                "shortSummary",
                r#"Briefly summarize the primary activity across the observations in one sentence, including the most identifying visible detail, such as vehicle color or clothing. For named subjects, always use their name."#,
            ),
        ],
    ),
];

const FRAME_ANNOTATIONS: &str = r##"- Each image below is immediately preceded by a text label giving its frame number and how many seconds into the sequence it was captured. Use these labels to track the order of events and the time between them.
- Some images below are preceded by notes from the camera's object tracker recording what changed at that point: an object being first detected, starting to move, reversing direction, stopping, or no longer being detected. These notes come from tracking data rather than from the images, and they are reliable. Use them to establish how many distinct activities occur and in what order, and describe every one of them.
- The notes say when something changed, not why. In particular, an object is no longer detected whenever the tracker loses sight of it, which happens when it leaves the frame and also when it goes out of view behind or inside something. Look at the frames before and after each note to determine what actually happened."##;

const REVIEW_DESCRIPTION: &str = r##"
Your task is to analyze a sequence of images taken in chronological order from a security camera.

## Normal Activity Patterns for This Property

{context}

## Task Instructions

Describe the scene based on observable actions and movements, evaluate the activity against the Activity Indicators above, and assign a potential_threat_level (0, 1, or 2) by applying the threat level indicators consistently.

## Analysis Guidelines

When forming your description:
- **Treat "Objects in Scene" as the list of tracked subjects to describe.** Do not introduce additional people or vehicles that are not present in this list. You may freely reference other items, surfaces, and environmental details visible in the frames when describing what the listed subjects are doing.
- **Describe the most likely activity from visible cues across the sequence**: the subject's path, what they are carrying, and what they interact with. Avoid asserting completed outcomes you do not observe; describe in-progress actions rather than results.
- Describe what you observe: actions, movements, interactions with objects and the environment. Include any observable environmental changes (e.g., lighting changes triggered by activity).
- Note visible details such as clothing, items being carried or placed, tools or equipment present, and how they interact with the property or objects.
- Consider the full sequence chronologically: what happens from start to finish, how duration and actions relate to the location and objects involved.
- **Use the actual timestamp provided in "Activity started at"** below for time of day context; do not infer time from image brightness or darkness. Unusual hours (late night/early morning) should increase suspicion when the observable behavior itself appears questionable. However, recognize that some legitimate activities can occur at any hour.
- **Consider duration as a primary factor**: Apply the duration thresholds defined in the activity patterns above. Brief sequences during normal hours with apparent purpose typically indicate normal activity unless explicit suspicious actions are visible.
- **Weigh all evidence holistically**: Match the activity against the normal and suspicious patterns defined above, then evaluate based on the complete context (zone, objects, time, actions, duration). Apply the threat level indicators consistently. Use your judgment for edge cases.

## Response Field Guidelines

Respond with a JSON object matching the provided schema. Field-specific guidance:
- `observations`: {observations}
- `scene`: {scene}
- `title`: {title}
- `shortSummary`: {shortSummary}
- `potential_threat_level`: {potential_threat_level}
{concerns}

## Sequence Details

- Camera: {camera}
- Total frames: {frames} (Frame 1 = earliest, Frame {frames} = latest){annotations}
- Activity started at {start} and lasted {duration} seconds
- Zones involved: {zones}{state_changes}

## Objects in Scene

Each line represents a detection state, not necessarily unique individuals. The `←` symbol separates a recognized subject's name from their object type, use only the name (before the `←`) in your response, not the type after it. The same subject may appear across multiple lines if detected multiple times.

**Note: Unidentified objects (without names) are NOT indicators of suspicious activity; they simply mean the system hasn't identified that object.**
{objects}

{language}
"##;

const REVIEW_SUMMARY: &str = r##"
You are a security officer writing a concise security report.

Time range: {time_range}

Input format: Each event is a JSON object with:
- "title", "scene", "confidence", "potential_threat_level" (0-2), "other_concerns", "camera", "time", "start_time", "end_time"
- "context": array of related events from other cameras that occurred during overlapping time periods{state_changes_format}

**Note: Use the "scene" field for event descriptions in the report. Ignore any "shortSummary" field if present.**

Report Structure - Use this EXACT format:

# Security Summary - {time_range}

## Overview
[Write 1-2 sentences summarizing the overall activity pattern during this period.]

---

## Timeline

[Group events by time periods (e.g., "Morning (6:00 AM - 12:00 PM)", "Afternoon (12:00 PM - 5:00 PM)", "Evening (5:00 PM - 9:00 PM)", "Night (9:00 PM - 6:00 AM)"). Use appropriate time blocks based on when events occurred.]

### [Time Block Name]

**HH:MM AM/PM** | [Camera Name] | [Threat Level Indicator]
- [Event title]: [Clear description incorporating contextual information from the "context" array]
- Context: [If context array has items, mention them here, e.g., "Delivery truck present on Front Driveway Cam (HH:MM AM/PM)"]
- Assessment: [Brief assessment incorporating context - if context explains the event, note it here]

[Repeat for each event in chronological order within the time block]

---

## Summary
[One sentence summarizing the period. If all events are normal/explained: "Routine activity observed." If review needed: "Some activity requires review but no security concerns." If security concerns: "Security concerns requiring immediate attention."]

Guidelines:
- List ALL events in chronological order, grouped by time blocks
- Threat level indicators: ✓ Normal, ⚠️ Needs review, 🔴 Security concern
- Integrate contextual information naturally - use the "context" array to enrich each event's description
- If context explains the event (e.g., delivery truck explains person at door), describe it accordingly (e.g., "delivery person" not "unidentified person")
- Be concise but informative - focus on what happened and what it means
- If contextual information makes an event clearly normal, reflect that in your assessment
- Only create time blocks that have events - don't create empty sections
"##;

pub struct ReviewContext<'a> {
    pub camera: String,
    pub start: String,
    pub duration: i64,
    pub zones: Vec<String>,
    pub objects: Vec<String>,
    pub state_changes: Vec<String>,
    pub concerns: &'a [String],
    pub activity: &'a str,
    pub language: Option<&'a str>,
    pub style: &'a str,
}

fn bullets(items: &[String]) -> String {
    items.iter().map(|item| format!("\n- {item}")).collect()
}

fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let value = rest.find('}').and_then(|end| {
            let (_, value) = values.iter().find(|(name, _)| *name == &rest[1..end])?;
            Some((end, value))
        });
        match value {
            Some((end, value)) => {
                out.push_str(value);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

pub fn review_description(review: &ReviewContext, frames: usize, captioned: bool) -> String {
    let concerns = if review.concerns.is_empty() {
        String::new()
    } else {
        format!(
            "\n- `other_concerns` (list of strings): Include a list of any of the following concerns that are occurring:\n    - {}",
            review.concerns.join("\n    - ")
        )
    };
    let state_changes = if review.state_changes.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n## State Changes\n\nThe camera's state classifiers watch fixed areas of the scene and reported these changes. They come from the classifiers rather than from the images, and they are reliable. Describe each one where it fits in the sequence of events.{}",
            bullets(&review.state_changes)
        )
    };
    let objects = if review.objects.is_empty() {
        "\n- (No objects detected)".to_string()
    } else {
        bullets(&review.objects)
    };
    let zones = if review.zones.is_empty() {
        "None".to_string()
    } else {
        review.zones.join(", ")
    };
    let language = review
        .language
        .map(|l| format!("Provide your answer in {l}"))
        .unwrap_or_default();
    let annotations = if captioned {
        format!("\n{FRAME_ANNOTATIONS}")
    } else {
        String::new()
    };
    let (frames, duration) = (frames.to_string(), review.duration.to_string());
    let style = RESPONSE_STYLES
        .iter()
        .find(|(name, _)| *name == review.style)
        .map_or(&[][..], |(_, fields)| fields);
    let mut values = vec![
        ("annotations", annotations.as_str()),
        ("camera", &review.camera),
        ("concerns", &concerns),
        ("context", review.activity),
        ("duration", &duration),
        ("frames", &frames),
        ("language", &language),
        ("objects", &objects),
        ("start", &review.start),
        ("state_changes", &state_changes),
        ("zones", &zones),
    ];
    values.extend(style);
    values.extend(FIELD_GUIDELINES);
    fill(REVIEW_DESCRIPTION, &values)
}

/// Strict providers want every property to be required.
pub fn review_schema(concerns: bool) -> Value {
    let mut schema = json!({
        "title": "ReviewMetadata",
        "type": "object",
        "properties": {
            "observations": {
                "type": "array",
                "items": { "type": "string", "minLength": 20, "maxLength": 200 },
                "minItems": 3,
                "maxItems": 8,
                "description": "Enumerate the significant observations across all frames, in chronological order.",
            },
            "scene": {
                "type": "string",
                "minLength": 150,
                "maxLength": 600,
                "description": "A chronological narrative of what happens from start to finish, drawing directly from the items in observations.",
            },
            "title": {
                "type": "string",
                "maxLength": 80,
                "description": "Title for the activity.",
            },
            "shortSummary": {
                "type": "string",
                "minLength": 70,
                "maxLength": 140,
                "description": "A brief summary for the activity.",
            },
            "confidence": {
                "type": "number",
                "minimum": 0.0,
                "maximum": 1.0,
                "description": "Confidence in the analysis as a decimal between 0.0 and 1.0, where 0.0 means no confidence and 1.0 means complete confidence. Express ONLY as a decimal.",
            },
            "potential_threat_level": {
                "type": "integer",
                "minimum": 0,
                "maximum": 2,
                "description": "Threat level: 0 = normal, 1 = suspicious, 2 = critical threat.",
            },
        },
        "required": ["observations", "scene", "title", "shortSummary", "confidence", "potential_threat_level"],
    });
    if concerns {
        schema["properties"]["other_concerns"] = json!({
            "type": "array",
            "items": { "type": "string" },
            "description": "Other concerns highlighted by the user that are observed.",
        });
        schema["required"]
            .as_array_mut()
            .unwrap()
            .push(json!("other_concerns"));
    }
    schema
}

pub fn review_summary(time_range: &str, events: &[Value], language: Option<&str>) -> String {
    let changed = |event: &Value| event.get("state_changes").is_some();
    let state_changes = if events.iter().any(|event| {
        changed(event)
            || event["context"]
                .as_array()
                .is_some_and(|context| context.iter().any(changed))
    }) {
        "\n- \"state_changes\" (only on some events): changes to monitored areas reported by the camera's state classifiers, which are reliable"
    } else {
        ""
    };
    let mut prompt = fill(
        REVIEW_SUMMARY,
        &[
            ("time_range", time_range),
            ("state_changes_format", state_changes),
        ],
    );
    prompt.push_str("\n\nEvents:\n");
    for event in events {
        prompt.push_str(&format!("\n{event}\n"));
    }
    if let Some(language) = language {
        prompt.push_str(&format!("\nProvide your answer in {language}"));
    }
    prompt
}

/// Fill in a user's template, where `{{` and `}}` stand for braces.
pub fn object_description(template: &str, event: &Value) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with("{{") || rest.starts_with("}}") {
            out.push_str(&rest[..1]);
            rest = &rest[2..];
            continue;
        }
        let end = rest
            .find('}')
            .filter(|_| rest.starts_with('{'))
            .ok_or("the GenAI prompt has an unmatched brace")?;
        let name = &rest[1..end];
        let value = event
            .get(name)
            .ok_or_else(|| format!("invalid key in GenAI prompt: {name}"))?;
        match value {
            Value::Null => out.push_str("None"),
            Value::String(text) => out.push_str(text),
            other => out.push_str(&other.to_string()),
        }
        rest = &rest[end + 1..];
    }
    Ok(out + rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_prompts_take_event_fields() {
        let event = json!({"label": "person", "sub_label": null, "zones": ["yard"]});
        assert_eq!(
            object_description("A {label} ({sub_label}) in {zones} {{x}}", &event).unwrap(),
            "A person (None) in [\"yard\"] {x}"
        );
        assert!(object_description("{nope}", &event).is_err());
        assert!(object_description("{label", &event).is_err());
    }

    #[test]
    fn the_review_prompt_is_complete() {
        let concerns = ["Pets on the sofa".to_string()];
        let review = ReviewContext {
            camera: "Front {objects}".into(),
            start: "Friday, 09:00 AM".into(),
            duration: 12,
            zones: vec!["Porch".into()],
            objects: vec!["Bob ← person".into()],
            state_changes: vec!["gate changed from closed to open, 3s into the activity".into()],
            concerns: &concerns,
            activity: "Nothing odd",
            language: Some("Dutch"),
            style: "concise",
        };
        let prompt = review_description(&review, 5, true);
        for part in [
            "- Camera: Front {objects}",
            "Total frames: 5",
            "- Bob ← person",
            "Pets on the sofa",
            "## State Changes",
            "terse label of two to four words",
            "Must be consistent with your scene",
            "Provide your answer in Dutch",
            "text label giving its frame number",
        ] {
            assert!(prompt.contains(part), "{part}");
        }
        for name in ["scene", "title", "zones", "context", "annotations"] {
            assert!(!prompt.contains(&format!("{{{name}}}")), "{name}");
        }
        assert!(review_schema(true)["required"].as_array().unwrap().len() == 7);
    }
}
