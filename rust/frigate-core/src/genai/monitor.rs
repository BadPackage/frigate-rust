//! Watches one camera with the `chat` provider until a condition is met.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use super::descriptions::strip_code_fence;
use crate::api::state::{ApiState, now_ts};
use crate::{api, images};

const RETRY: Duration = Duration::from_secs(30);
const NO_FRAME_RETRY: Duration = Duration::from_secs(10);
/// Without zones objects are seen all the time, so wait at least this long.
const COOLDOWN: Duration = Duration::from_secs(10);
const MAX_TURNS: usize = 10;
const MAX_HEIGHT: u32 = 480;

#[derive(Debug, Clone, Default, Serialize)]
pub struct WatchJob {
    pub id: String,
    pub job_type: &'static str,
    pub status: &'static str,
    pub start_time: f64,
    pub end_time: Option<f64>,
    pub error_message: Option<String>,
    pub results: Option<Value>,
    pub camera: String,
    pub condition: String,
    pub max_duration_minutes: u32,
    pub labels: Vec<String>,
    pub zones: Vec<String>,
    pub last_reasoning: String,
    pub notification_message: String,
    pub iteration_count: u32,
    pub username: String,
}

#[derive(Default)]
pub struct Monitor {
    current: Mutex<Option<(WatchJob, Arc<AtomicBool>)>>,
}

impl Monitor {
    pub fn job(&self) -> Option<WatchJob> {
        let current = self.current.lock().unwrap();
        current.as_ref().map(|(job, _)| job.clone())
    }

    /// Fails with the id of the running job if there is one.
    pub fn start(&self, api: &ApiState, mut job: WatchJob) -> Result<String, String> {
        let mut current = self.current.lock().unwrap();
        if let Some((running, _)) = current.as_ref().filter(|(j, _)| j.status == "running") {
            return Err(running.id.clone());
        }
        job.id = format!("{:012x}", rand::random::<u64>() >> 16);
        job.job_type = "vlm_watch";
        job.status = "running";
        job.start_time = now_ts();
        let cancel = Arc::new(AtomicBool::new(false));
        *current = Some((job.clone(), cancel.clone()));
        drop(current);
        let id = job.id.clone();
        let api = api.clone();
        std::thread::spawn(move || Watch { api, job, cancel }.run());
        Ok(id)
    }

    pub fn stop(&self) -> bool {
        let mut current = self.current.lock().unwrap();
        let Some((job, cancel)) = current.as_mut().filter(|(j, _)| j.status == "running") else {
            return false;
        };
        cancel.store(true, Ordering::Release);
        job.status = "cancelled";
        true
    }
}

#[derive(Debug, PartialEq)]
struct Verdict {
    met: bool,
    next: Duration,
    reasoning: String,
    message: String,
}

fn parse_verdict(reply: &str) -> Option<Verdict> {
    let reply: Value = serde_json::from_str(strip_code_fence(reply)).ok()?;
    let text = |key: &str| reply[key].as_str().unwrap_or_default().to_string();
    let next = reply["next_run_in"].as_f64().unwrap_or(30.0);
    reply.is_object().then(|| Verdict {
        met: reply["condition_met"] == true,
        next: Duration::from_secs(next.clamp(1.0, 300.0) as u64),
        reasoning: text("reasoning"),
        message: text("notification_message"),
    })
}

fn system_prompt(job: &WatchJob) -> String {
    let mut focus = Vec::new();
    if !job.labels.is_empty() {
        focus.push(format!("object types: {}", job.labels.join(", ")));
    }
    if !job.zones.is_empty() {
        focus.push(format!("zones: {}", job.zones.join(", ")));
    }
    let focus = if focus.is_empty() {
        String::new()
    } else {
        format!("\nFocus on {}.\n", focus.join(" and "))
    };
    let condition = &job.condition;
    format!(
        r#"You are monitoring a security camera. Your task: determine when "{condition}" occurs.
{focus}
You will receive a sequence of frames over time. Use the conversation history to understand what is stationary vs. actively changing.

For each frame respond with JSON only:
{{"condition_met": <true/false>, "next_run_in": <integer seconds 1-300>, "reasoning": "<brief explanation>", "notification_message": "<natural language notification>"}}

Guidelines for notification_message:
- Only required when condition_met is true.
- Write a short, natural notification a user would want to receive on their phone.
- Example: "Your package has been delivered to the front porch."

Guidelines for next_run_in:
- Scene is empty / nothing of interest visible: 60-300.
- Relevant object(s) visible anywhere in frame (even outside the target zone): 3-10. They may be moving toward the zone.
- Condition is actively forming (object approaching zone or threshold): 1-5.
- Set condition_met to true only when you are confident the condition is currently met.
- Keep reasoning to 1-2 sentences."#
    )
}

struct Watch {
    api: ApiState,
    job: WatchJob,
    cancel: Arc<AtomicBool>,
}

impl Watch {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn run(mut self) {
        self.publish();
        let result = self.watch();
        self.job.end_time = Some(now_ts());
        match result {
            _ if self.cancelled() => self.job.status = "cancelled",
            Ok(()) => self.job.status = "success",
            Err(e) => {
                self.job.status = "failed";
                self.job.error_message = Some(e);
            }
        }
        self.publish();
    }

    fn publish(&self) {
        {
            let mut current = self.api.genai.monitor.current.lock().unwrap();
            if let Some((job, _)) = current.as_mut().filter(|(j, _)| j.id == self.job.id) {
                *job = self.job.clone();
            }
        }
        if let Ok(job) = serde_json::to_value(&self.job) {
            self.api.dispatcher.update_job_state(job);
        }
    }

    fn watch(&mut self) -> Result<(), String> {
        let detections = zmq::Context::new()
            .socket(zmq::SUB)
            .map_err(|e| e.to_string())?;
        let _ = detections.set_subscribe(b"detection/video");
        let _ = detections.set_rcvtimeo(500);
        detections
            .connect(&self.api.cfg().ipc.proxy_sub)
            .map_err(|e| e.to_string())?;

        let minutes = u64::from(self.job.max_duration_minutes);
        let deadline = Instant::now() + Duration::from_secs(minutes * 60);
        let mut conversation = vec![json!({"role": "system", "content": system_prompt(&self.job)})];
        while !self.cancelled() {
            if Instant::now() > deadline {
                return Err(format!("Monitor timed out after {minutes} minutes"));
            }
            let next = match self.look(&mut conversation) {
                Ok(Some(verdict)) => {
                    if self.cancelled() {
                        break;
                    }
                    self.job.last_reasoning = verdict.reasoning;
                    self.job.notification_message = verdict.message;
                    self.job.iteration_count += 1;
                    self.publish();
                    if verdict.met {
                        self.notify();
                        return Ok(());
                    }
                    verdict.next
                }
                Ok(None) => {
                    self.job.last_reasoning = "Camera frame unavailable".to_string();
                    NO_FRAME_RETRY
                }
                Err(e) => {
                    crate::warning!("The monitor of {} got no answer: {e}", self.job.camera);
                    RETRY
                }
            };
            self.wait(
                &detections,
                next.min(deadline - Instant::now().min(deadline)),
            );
        }
        Ok(())
    }

    fn look(&self, conversation: &mut Vec<Value>) -> Result<Option<Verdict>, String> {
        let (_, _, client) = self
            .api
            .genai
            .client_for_role("chat")
            .ok_or("no GenAI provider has the chat role")?;
        let Some(frame) = api::media::current_frame(&self.job.camera, Default::default()) else {
            return Ok(None);
        };
        let frame = if frame.height() > MAX_HEIGHT {
            frame.thumbnail(u32::MAX, MAX_HEIGHT)
        } else {
            frame
        };
        let jpeg = images::jpeg(&frame, 85).ok_or("the frame can't be encoded")?;
        let time = jiff::ZonedDateTime::now().strftime("%H:%M:%S").to_string();
        conversation.push(json!({ "role": "user", "content": [
            { "type": "text", "text": format!("Frame captured at {time}.") },
            { "type": "image_url", "image_url": { "url": super::openai::data_url(&jpeg) } },
        ] }));
        let reply = client.chat_with_tools(conversation, &[], None);
        let content = reply.map(|r| r.content.unwrap_or_default());
        let content = match content {
            Ok(content) if !content.is_empty() => content,
            other => {
                conversation.pop();
                return Err(other.err().unwrap_or("empty reply".to_string()));
            }
        };
        conversation.push(json!({ "role": "assistant", "content": content }));
        if conversation.len() > 1 + 2 * MAX_TURNS {
            conversation.drain(1..3);
        }
        parse_verdict(&content)
            .map(Some)
            .ok_or_else(|| "the reply is not the JSON that was asked for".to_string())
    }

    /// Wait for `longest`, or until a matching object shows up.
    fn wait(&self, detections: &zmq::Socket, longest: Duration) {
        while detections.recv_bytes(zmq::DONTWAIT).is_ok() {}
        let started = Instant::now();
        let earliest = if self.job.zones.is_empty() {
            COOLDOWN
        } else {
            Duration::ZERO
        };
        let mut seen = false;
        while !self.cancelled() && started.elapsed() < longest {
            if seen && started.elapsed() >= earliest {
                return;
            }
            let Ok(Ok(message)) = detections.recv_string(0) else {
                continue;
            };
            seen = seen
                || message
                    .split_once(' ')
                    .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
                    .is_some_and(|body| body[0] == self.job.camera && self.matches(&body[3]));
        }
    }

    fn matches(&self, objects: &Value) -> bool {
        let has = |wanted: &[String], found: &Value| {
            wanted.is_empty() || wanted.iter().any(|w| found == w)
        };
        objects.as_array().into_iter().flatten().any(|object| {
            let zones = object["current_zones"].as_array();
            has(&self.job.labels, &object["label"])
                && (self.job.zones.is_empty()
                    || zones.is_some_and(|z| z.iter().any(|zone| has(&self.job.zones, zone))))
        })
    }

    fn notify(&self) {
        let job = &self.job;
        let message = if job.notification_message.is_empty() {
            &job.last_reasoning
        } else {
            &job.notification_message
        };
        let payload = json!({
            "camera": job.camera,
            "condition": job.condition,
            "message": message,
            "reasoning": job.last_reasoning,
            "job_id": job.id,
        });
        self.api.dispatcher.publish(
            "camera_monitoring",
            Value::String(payload.to_string()),
            false,
            false,
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts_are_read_from_replies() {
        let verdict = parse_verdict(
            "```json\n{\"condition_met\": true, \"next_run_in\": 900, \"reasoning\": \"r\"}\n```",
        )
        .unwrap();
        assert!(verdict.met);
        assert_eq!(verdict.next, Duration::from_secs(300));
        assert_eq!(verdict.message, "");
        assert_eq!(parse_verdict("no"), None);
        assert_eq!(parse_verdict("[]"), None);
    }
}
