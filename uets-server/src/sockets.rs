use std::{
    collections::{BTreeMap, HashMap},
    future::ready,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use socketioxide::{
    SocketIo,
    extract::{Data, SocketRef},
};

const MAX_GAMES: usize = 1_024;
const MAX_QUESTIONS: usize = 256;
const REPLAY_TTL: Duration = Duration::from_secs(3_600);

struct Connection {
    client_id: String,
    game_id: String,
}

struct Game {
    answers: BTreeMap<u32, [u64; 4]>,
    members: usize,
    touched: Instant,
}

impl Game {
    fn new(now: Instant) -> Self {
        Self {
            answers: BTreeMap::new(),
            members: 0,
            touched: now,
        }
    }
}

#[derive(Default)]
struct State {
    connections: HashMap<String, Connection>,
    games: HashMap<String, Game>,
}

pub fn register(io: &SocketIo) {
    let io = io.clone();
    let state = Arc::new(Mutex::new(State::default()));
    let cleanup = Arc::downgrade(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            let Some(state) = cleanup.upgrade() else {
                break;
            };
            if let Ok(mut state) = state.lock() {
                state.prune(Instant::now());
            }
        }
    });

    // Handle packets before returning a future to preserve their receive order.
    io.clone().ns("/", move |socket: SocketRef| {
        tracing::info!(id = %socket.id, "ws connect");
        for event in ["identify", "answer", "reset_question"] {
            let state = state.clone();
            let io = io.clone();
            socket.on(event, move |socket: SocketRef, Data(data): Data<Value>| {
                if let Ok(mut state) = state.lock()
                    && socket.connected()
                {
                    state.handle(&socket, &io, event, data);
                }
                ready(())
            });
        }
        let state = state.clone();
        socket.on_disconnect(move |socket: SocketRef| {
            if let Ok(mut state) = state.lock() {
                if let Some(conn) = state.disconnect(&socket.id.to_string(), Instant::now()) {
                    tracing::info!(id = %socket.id, client_id = conn.client_id, game_id = conn.game_id, "ws disconnect");
                } else {
                    tracing::info!(id = %socket.id, "ws disconnect");
                }
            }
            ready(())
        });
        ready(())
    });
}

impl State {
    fn prune(&mut self, now: Instant) {
        self.games
            .retain(|_, game| game.members > 0 || now.duration_since(game.touched) < REPLAY_TTL);
    }

    fn make_space(&mut self, game_id: &str, now: Instant) -> bool {
        self.prune(now);
        if self.games.contains_key(game_id) || self.games.len() < MAX_GAMES {
            return true;
        }
        let oldest = self
            .games
            .iter()
            .filter(|(_, game)| game.members == 0)
            .min_by_key(|(_, game)| game.touched)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.games.remove(&id);
            true
        } else {
            false
        }
    }

    fn disconnect(&mut self, socket_id: &str, now: Instant) -> Option<Connection> {
        let conn = self.connections.remove(socket_id)?;
        if let Some(game) = self.games.get_mut(&conn.game_id) {
            game.members = game.members.saturating_sub(1);
            game.touched = now;
        }
        Some(conn)
    }

    fn identify(&mut self, socket: &SocketRef, data: &Value) {
        let (Some(client_id), Some(game_id)) = (id(&data["clientId"]), id(&data["gameId"])) else {
            error(socket, "Invalid identification");
            return;
        };
        let now = Instant::now();
        if !self.make_space(&game_id, now) {
            error(socket, "Too many active games");
            return;
        }
        if let Some(conn) = self.disconnect(&socket.id.to_string(), now) {
            socket.leave(room(&conn.game_id));
        }
        let game = self
            .games
            .entry(game_id.clone())
            .or_insert_with(|| Game::new(now));
        game.members += 1;
        game.touched = now;
        socket.join(room(&game_id));
        for (question, counts) in &game.answers {
            let _ = socket.emit("answer_counts", &answer_counts(*question, counts));
        }
        tracing::info!(id = %socket.id, %client_id, %game_id, "ws identify");
        self.connections
            .insert(socket.id.to_string(), Connection { client_id, game_id });
    }

    fn handle(&mut self, socket: &SocketRef, io: &SocketIo, event: &str, data: Value) {
        if event == "identify" {
            self.identify(socket, &data);
            return;
        }
        let Some(conn) = self.connections.get(&socket.id.to_string()) else {
            error(socket, "Not identified");
            return;
        };
        if let Some(game_id) = data.get("gameId")
            && id(game_id).as_deref() != Some(conn.game_id.as_str())
        {
            error(socket, "Game does not match identification");
            return;
        }
        let Some(question) = data
            .get("questionIndex")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok())
        else {
            error(socket, "Invalid question index");
            return;
        };
        let game_id = conn.game_id.clone();
        let Some(game) = self.games.get_mut(&game_id) else {
            return;
        };
        if event == "answer" {
            let Some(choices) = choices(&data["choices"]) else {
                error(socket, "Invalid choices");
                return;
            };
            if !game.answers.contains_key(&question) && game.answers.len() >= MAX_QUESTIONS {
                error(socket, "Too many questions");
                return;
            }
            let counts = game.answers.entry(question).or_insert([0; 4]);
            for choice in choices {
                counts[choice] = counts[choice].saturating_add(1);
            }
            broadcast(
                io,
                &game_id,
                "answer_counts",
                &answer_counts(question, counts),
            );
        } else {
            game.answers.remove(&question);
            broadcast(
                io,
                &game_id,
                "question_reset",
                &json!({"questionIndex": question}),
            );
        }
        game.touched = Instant::now();
    }
}

fn id(value: &Value) -> Option<String> {
    let id = match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => {
            if let Some(number) = value.as_i64() {
                number.to_string()
            } else if let Some(number) = value.as_u64() {
                number.to_string()
            } else {
                value.as_f64()?.to_string()
            }
        }
        _ => return None,
    };
    (!id.trim().is_empty() && id.len() <= 128).then_some(id)
}

fn choices(value: &Value) -> Option<Vec<usize>> {
    let choices = value.as_array()?;
    if choices.len() > 4 {
        return None;
    }
    choices
        .iter()
        .map(|choice| {
            choice
                .as_u64()
                .filter(|choice| *choice < 4)
                .map(|choice| choice as usize)
        })
        .collect()
}

fn room(game_id: &str) -> String {
    format!("game:{game_id}")
}

fn answer_counts(question: u32, counts: &[u64; 4]) -> Value {
    json!({"questionIndex": question, "counts": {
        "0": counts[0], "1": counts[1], "2": counts[2], "3": counts[3]
    }})
}

fn broadcast(io: &SocketIo, game_id: &str, event: &str, data: &Value) {
    for member in io.to(room(game_id)).sockets() {
        let _ = member.emit(event, data);
    }
}

fn error(socket: &SocketRef, message: &str) {
    let _ = socket.emit("error", &json!({"message": message}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ids_choices_and_count_shape() {
        assert_eq!(id(&json!(123)), id(&json!("123")));
        assert_eq!(id(&json!(123.0)), id(&json!("123")));
        for value in [
            Value::Null,
            json!(true),
            json!({}),
            json!(" "),
            json!("x".repeat(129)),
        ] {
            assert!(id(&value).is_none());
        }
        assert_eq!(choices(&json!([0, 3])), Some(vec![0, 3]));
        for value in [
            Value::Null,
            json!([4]),
            json!([-1]),
            json!([0, "1"]),
            json!([1.5]),
            json!([null]),
            json!([0, 1, 2, 3, 0]),
        ] {
            assert!(choices(&value).is_none());
        }
        assert_eq!(
            answer_counts(2, &[1, 0, 2, 0]),
            json!({"questionIndex": 2, "counts": {"0": 1, "1": 0, "2": 2, "3": 0}})
        );
    }

    #[test]
    fn keeps_replay_until_idle_timeout_and_protects_active_games() {
        let now = Instant::now();
        let mut state = State::default();
        let mut active = Game::new(now - REPLAY_TTL);
        active.members = 1;
        state.games.insert("active".into(), active);
        state.games.insert("recent".into(), Game::new(now));
        state
            .games
            .insert("expired".into(), Game::new(now - REPLAY_TTL));
        state.prune(now);
        assert!(state.games.contains_key("active"));
        assert!(state.games.contains_key("recent"));
        assert!(!state.games.contains_key("expired"));
        state.connections.insert(
            "socket".into(),
            Connection {
                client_id: "client".into(),
                game_id: "active".into(),
            },
        );
        state.disconnect("socket", now);
        state.prune(now);
        assert!(state.games.contains_key("active"));
        state.prune(now + REPLAY_TTL);
        assert!(state.games.is_empty());
    }

    #[test]
    fn evicts_idle_games_at_capacity_without_evicting_active_games() {
        let now = Instant::now();
        let mut state = State::default();
        for index in 0..MAX_GAMES {
            let mut game = Game::new(now);
            game.members = 1;
            state.games.insert(index.to_string(), game);
        }
        assert!(!state.make_space("new", now));
        assert!(state.make_space("0", now));
        state.games.get_mut("0").unwrap().members = 0;
        assert!(state.make_space("new", now));
        assert_eq!(state.games.len(), MAX_GAMES - 1);
        assert!(!state.games.contains_key("0"));
    }
}
