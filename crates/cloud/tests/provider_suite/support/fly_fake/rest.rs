//! The control plane of the fake: the answers and completion events of the documentation.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use wiremock::{Request, Respond, ResponseTemplate};

use super::{Fake, Sprite, lock};

pub struct Rest(pub Arc<Fake>);

fn record(name: &str, sprite: &Sprite) -> Value {
    let status = match (sprite.deleting, sprite.running) {
        (true, _) => "deleting",
        (false, true) => "running",
        (false, false) => "cold",
    };
    json!({
        "name": name,
        "ref": format!("spr-{name}"),
        "status": status,
        "config": {"max_ram_gb": 32, "ephemeral_disk": false},
        "spend_limit": {"amount_cents": 500},
    })
}

fn error(status: u16, code: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({"error": {"code": code}}))
}

fn events(events: &[Value]) -> ResponseTemplate {
    let body: String = events.iter().map(|event| format!("{event}\n")).collect();
    ResponseTemplate::new(200).set_body_string(body)
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

impl Rest {
    fn create(&self, name: &str) -> ResponseTemplate {
        let fake = &self.0;
        let mut sprites = lock(&fake.sprites);
        if sprites.contains_key(name) {
            return error(409, "already_exists");
        }
        fs::create_dir_all(fake.home(name)).unwrap();
        let sprite = Sprite::default();
        let body = record(name, &sprite);
        sprites.insert(name.to_owned(), sprite);
        ResponseTemplate::new(201).set_body_json(body)
    }

    /// A request on one sprite that exists.
    fn on_sprite(
        &self,
        method: &str,
        name: &str,
        action: Option<&str>,
        body: &Value,
    ) -> ResponseTemplate {
        let fake = &self.0;
        let checkpoints = fake.base.path().join(".checkpoints").join(name);
        let mut sprites = lock(&fake.sprites);
        let Some(sprite) = sprites.get_mut(name) else {
            return error(404, "not_found");
        };
        match (method, action) {
            ("GET", None) => ResponseTemplate::new(200).set_body_json(record(name, sprite)),
            ("DELETE", None) => {
                if fake.deleting_mode.load(Ordering::SeqCst) {
                    sprite.deleting = true;
                } else {
                    sprites.remove(name);
                }
                ResponseTemplate::new(204)
            }
            ("POST", Some("start")) => {
                sprite.running = true;
                events(&[json!({"type": "sprite_resumed", "status": "running", "name": name})])
            }
            ("POST", Some("stop")) => {
                sprite.running = false;
                events(&[json!({"type": "sprite_stopped", "status": "stopped", "name": name})])
            }
            ("POST", Some("checkpoint")) => {
                sprite.checkpoints += 1;
                let id = format!("v{}", sprite.checkpoints);
                copy_tree(&fake.home(name), &checkpoints.join(&id)).unwrap();
                events(&[json!({"type": "info", "data": format!("  ID: {id}")})])
            }
            ("POST", Some("fork")) => {
                let source = checkpoints.join(body["id"].as_str().unwrap_or_default());
                let target = body["new_sprite_name"].as_str().unwrap_or_default();
                if !source.is_dir() {
                    return error(404, "not_found");
                }
                if sprites.contains_key(target) {
                    return error(409, "already_exists");
                }
                copy_tree(&source, &fake.home(target)).unwrap();
                let fork = Sprite::default();
                let event = json!({
                    "type": "fork", "sprite": record(target, &fork), "sprite_name": target,
                });
                sprites.insert(target.to_owned(), fork);
                events(&[event])
            }
            _ => error(404, "unknown_route"),
        }
    }
}

impl Respond for Rest {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let authorization = format!("Bearer {}", self.0.token);
        if request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(authorization.as_str())
        {
            return error(401, "unauthorized");
        }
        let method = request.method.as_str();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let segments: Vec<&str> = request.url.path().trim_matches('/').split('/').collect();
        match (method, segments.as_slice()) {
            ("POST", ["v1", "sprites"]) => self.create(body["name"].as_str().unwrap_or_default()),
            ("GET", ["v1", "sprites"]) => {
                let sprites: Vec<Value> = lock(&self.0.sprites)
                    .iter()
                    .map(|(name, sprite)| record(name, sprite))
                    .collect();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"sprites": sprites, "has_more": false}))
            }
            (_, ["v1", "sprites", name]) => self.on_sprite(method, name, None, &body),
            (_, ["v1", "sprites", name, action]) => {
                self.on_sprite(method, name, Some(action), &body)
            }
            ("GET", ["v1", "usage"]) => {
                let rows: Vec<Value> = lock(&self.0.sprites)
                    .keys()
                    .map(|name| json!({"sprite_ref": format!("spr-{name}")}))
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({"usage": rows, "partial": false}))
            }
            ("GET", ["v1", "usage", name]) => {
                if !lock(&self.0.sprites).contains_key(*name) {
                    return error(404, "not_found");
                }
                ResponseTemplate::new(200).set_body_json(json!({"usage": [], "partial": false}))
            }
            _ => error(404, "unknown_route"),
        }
    }
}
