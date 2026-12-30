//! The container of one request, from the first call on.

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::body::Bytes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::{DATA, InUse, MAX_FILE, config, file_ids, find, memory_mb, new_container, start};
use crate::{
    db::{Container, ContainerFile, File, now_ms},
    error::ApiError,
    files::{picture_type, sha256},
    proxy::{
        files,
        forward::new_id,
        internal,
        responses_chat::{Executed, Made, Output, code_tool, last_container},
        sandbox::{Error, Ran, Sandbox, Status},
    },
    state::{App, Caller},
};

/// More names of files are not told after a call.
const MAX_LISTED: usize = 20;

/// The files of a conversation that its code can read.
#[derive(Debug, Default)]
pub struct Attached {
    files: Vec<AttachedFile>,
}

#[derive(Debug)]
struct AttachedFile {
    /// What it is called in the container.
    name: String,
    sha256: Vec<u8>,
    content: Content,
}

#[derive(Debug)]
enum Content {
    Uploaded(File),
    Inline(Bytes),
}

impl Attached {
    /// Those that the tool names. The others follow, so that their names do not change later.
    ///
    /// # Errors
    ///
    /// If the database fails.
    pub async fn new(
        app: &App,
        caller: &Caller,
        request: &Map<String, Value>,
    ) -> Result<Self, ApiError> {
        let mut attached = Self::default();
        let container = code_tool(request).map(|tool| &tool["container"]);
        for id in container.map(file_ids).unwrap_or_default() {
            if caller.key.may_use_files()
                && let Some(file) = files::find(app, caller, id).await?
            {
                attached.add_uploaded(file);
            }
        }
        Ok(attached)
    }

    pub fn add_uploaded(&mut self, file: File) {
        let (name, sha256) = (file.name.clone(), file.sha256.clone());
        self.add(&name, sha256, Content::Uploaded(file));
    }

    pub fn add_inline(&mut self, name: &str, data: Bytes) {
        self.add(name, sha256(&data), Content::Inline(data));
    }

    /// Files with the same name get different ones.
    fn add(&mut self, name: &str, sha256: Vec<u8>, content: Content) {
        if self.path_of(name, &sha256).is_some() {
            return;
        }
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
            _ => (name, String::new()),
        };
        let mut free = name.to_owned();
        let mut number = 1;
        while self.files.iter().any(|file| file.name == free) {
            number += 1;
            free = format!("{stem} ({number}){extension}");
        }
        self.files.push(AttachedFile {
            name: free,
            sha256,
            content,
        });
    }

    /// Where the code finds a file.
    pub fn path_of(&self, name: &str, sha256: &[u8]) -> Option<String> {
        let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let mut files = self.files.iter();
        // The same content under another name is another file.
        let file = files.find(|file| {
            file.sha256 == sha256
                && (file.name == name || file.name.starts_with(&format!("{stem} (")))
        });
        file.map(|file| format!("{DATA}{}", file.name))
    }
}

struct Current {
    container: Container,
    is_started: bool,
    /// Whether the files of the conversation are in it.
    is_filled: bool,
    /// Whether there was another one before, which the model may count on.
    is_successor: bool,
    in_use: Option<InUse>,
}

/// Runs the code of one request, one piece after the other.
pub struct Session {
    app: Arc<App>,
    caller: Caller,
    sandbox: Sandbox,
    attached: Attached,
    /// Whether the client has named the container, so that no other one can take its place.
    is_named: bool,
    current: Mutex<Current>,
    /// The id of the current container, for those who cannot wait.
    id: StdMutex<String>,
    /// What code has written for earlier responses.
    made: Vec<Made>,
    ran: AtomicUsize,
}

impl Session {
    /// Nothing if the request has no code to run here. Nothing starts before the first call.
    ///
    /// # Errors
    ///
    /// If the database fails.
    pub async fn new(
        app: &Arc<App>,
        caller: &Caller,
        request: &Map<String, Value>,
        attached: Attached,
    ) -> Result<Option<Self>, ApiError> {
        let Some(tool) = code_tool(request) else {
            return Ok(None);
        };
        let Some(sandbox) = Sandbox::new(config(caller)) else {
            return Ok(None);
        };
        let named = tool["container"].as_str();
        let last = last_container(request);
        let found = match named.or(last) {
            Some(id) => find(app, caller, id).await.map(Some),
            None => Ok(None),
        };
        let found = match found {
            Err(ApiError::Missing(_)) => None,
            found => found?,
        };
        let is_running = |container: &Container| container.is_running(now_ms());
        let found = found.filter(|container| named.is_some() || is_running(container));
        let is_started = found.is_some();
        let container = match found {
            Some(container) => container,
            None => Container {
                memory_mb: memory_mb(caller, &tool["container"]["memory_limit"])?,
                ..new_container(caller)
            },
        };
        let mut made = Vec::new();
        if is_started {
            let files = app.db.container_files(&container.id).await;
            let files = files.map_err(|error| internal(&error))?;
            made.extend(files.into_iter().filter(|file| !file.by_user).map(as_made));
        }
        Ok(Some(Self {
            app: Arc::clone(app),
            caller: caller.clone(),
            sandbox,
            attached,
            is_named: named.is_some(),
            id: StdMutex::new(container.id.clone()),
            current: Mutex::new(Current {
                in_use: is_started.then(|| InUse::new(&container.id)),
                container,
                is_started,
                is_filled: false,
                is_successor: !is_started && last.is_some(),
            }),
            made,
            ran: AtomicUsize::new(0),
        }))
    }

    /// How many times code ran. This must not happen again for another backend.
    pub fn ran(&self) -> usize {
        self.ran.load(Ordering::Relaxed)
    }

    pub fn container(&self) -> String {
        let id = self.id.lock().unwrap_or_else(PoisonError::into_inner);
        id.clone()
    }

    pub fn made(&self) -> Vec<Made> {
        self.made.clone()
    }

    pub async fn run(&self, code: &str) -> Executed {
        self.ran.fetch_add(1, Ordering::Relaxed);
        let mut current = self.current.lock().await;
        let output = self.run_in(&mut current, code).await;
        if let Err(Error::Gone | Error::Ended(_)) = &output {
            self.lose(&mut current).await;
        }
        let container = current.container.id.clone();
        if output.is_err() && !self.is_named && !current.is_started {
            // The next call gets another one.
            self.replace(&mut current);
        }
        drop(current);
        let output = output.map_err(|error| match error {
            Error::Ended(why) => {
                format!("{why}. The container has ended, so variables and files are gone.")
            }
            error => error.to_string(),
        });
        Executed { container, output }
    }

    async fn run_in(&self, current: &mut Current, code: &str) -> Result<Output, Error> {
        let mut ran = self.attempt(current, code).await;
        // Nothing was done in a container that has expired, so the code can run in a new one.
        if matches!(ran, Err(Error::Gone)) && !self.is_named {
            self.lose(current).await;
            self.replace(current);
            ran = self.attempt(current, code).await;
        }
        let (notes, ran) = ran?;
        let id = &current.container.id;
        self.touch(id).await;
        let files = self.save(id, &ran).await;
        let mut output = output(ran, config(&self.caller).timeout_secs);
        output.files = files;
        for note in notes {
            output.note(&note);
        }
        Ok(output)
    }

    async fn attempt(
        &self,
        current: &mut Current,
        code: &str,
    ) -> Result<(Vec<String>, Ran), Error> {
        let notes = self.prepare(current).await?;
        let timeout_secs = config(&self.caller).timeout_secs;
        let ran = self.sandbox.run(&current.container.id, code, timeout_secs);
        Ok((notes, ran.await?))
    }

    /// Starts the container if it is a new one, and copies the files of the conversation. Returns
    /// what the model has to know about that.
    async fn prepare(&self, current: &mut Current) -> Result<Vec<String>, Error> {
        let mut notes = Vec::new();
        if !current.is_started {
            current.in_use = Some(InUse::new(&current.container.id));
            let now = now_ms();
            current.container.created_at = now;
            current.container.last_active_at = now;
            start(&self.app, &self.caller, &self.sandbox, &current.container).await?;
            current.is_started = true;
            if current.is_successor {
                notes.push(
                    "This is a new container, as the one from before has expired. Its variables \
                     and the files that were written there are gone."
                        .to_owned(),
                );
            }
        }
        if !current.is_filled {
            notes.extend(self.fill(&current.container.id).await?);
            current.is_filled = true;
        }
        Ok(notes)
    }

    /// Copies what is not there yet. The code may have changed the rest.
    async fn fill(&self, id: &str) -> Result<Vec<String>, Error> {
        if self.attached.files.is_empty() {
            return Ok(Vec::new());
        }
        let there = self.sandbox.files(id).await?;
        let there: HashSet<_> = there.into_iter().map(|entry| entry.path).collect();
        let (mut copied, mut notes) = (Vec::new(), Vec::new());
        for file in &self.attached.files {
            if there.contains(&file.name) {
                continue;
            }
            let content = match &file.content {
                Content::Inline(data) => Some(data.to_vec()),
                Content::Uploaded(file) => {
                    let data = files::content(&self.app, file).await;
                    data.map_err(|_| Error::Failed)?
                }
            };
            let Some(content) = content.filter(|content| content.len() <= MAX_FILE) else {
                notes.push(format!("The file {} is too large or gone", file.name));
                continue;
            };
            let bytes = i64::try_from(content.len()).unwrap_or(i64::MAX);
            match self.sandbox.put(id, &file.name, content).await {
                Ok(()) => copied.push(Self::entry(id, file.name.clone(), bytes, true)),
                Err(Error::Refused(why)) => {
                    notes.push(format!("The file {} could not be copied: {why}", file.name));
                }
                Err(error) => return Err(error),
            }
        }
        self.keep(&copied).await;
        Ok(notes)
    }

    fn entry(container: &str, path: String, bytes: i64, by_user: bool) -> ContainerFile {
        ContainerFile {
            id: new_id("cfile_"),
            container_id: container.to_owned(),
            path,
            bytes,
            by_user,
            created_at: now_ms(),
        }
    }

    /// Without the database, the files only have no ids.
    async fn keep(&self, files: &[ContainerFile]) -> Vec<ContainerFile> {
        if files.is_empty() {
            return Vec::new();
        }
        let saved = self.app.db.put_container_files(files).await;
        saved
            .inspect_err(|error| tracing::error!("{error:#}"))
            .unwrap_or_default()
    }

    async fn save(&self, container: &str, ran: &Ran) -> Vec<Made> {
        let files = ran.files.iter();
        let files: Vec<_> = files
            .map(|file| Self::entry(container, file.path.clone(), file.bytes, false))
            .collect();
        self.keep(&files).await.into_iter().map(as_made).collect()
    }

    async fn touch(&self, id: &str) {
        if let Err(error) = self.app.db.touch_container(id, now_ms()).await {
            tracing::error!("{error:#}");
        }
    }

    async fn lose(&self, current: &mut Current) {
        if let Err(error) = self.app.db.lose_container(&current.container.id).await {
            tracing::error!("{error:#}");
        }
        current.is_successor |= current.is_started;
        current.is_started = false;
    }

    /// Puts another container in the place of one that is gone or did not start.
    fn replace(&self, current: &mut Current) {
        current.container = Container {
            memory_mb: current
                .container
                .memory_mb
                .min(config(&self.caller).max_memory_mb),
            ..new_container(&self.caller)
        };
        current.is_filled = false;
        current.in_use = None;
        let mut id = self.id.lock().unwrap_or_else(PoisonError::into_inner);
        id.clone_from(&current.container.id);
    }
}

fn as_made(file: ContainerFile) -> Made {
    Made {
        id: file.id,
        path: file.path,
    }
}

fn output(ran: Ran, timeout_secs: u64) -> Output {
    let mut output = Output {
        logs: ran.logs,
        ..Output::default()
    };
    for image in ran.images {
        let start = STANDARD.decode(&image);
        // It is shown to the user, so it must be what it says.
        if let Some(kind) = start.ok().as_deref().and_then(picture_type) {
            output.images.push(format!("data:{kind};base64,{image}"));
        }
    }
    match ran.status {
        Status::Completed | Status::Failed => {}
        Status::Timeout => {
            output.note(&format!(
                "The code was stopped after {timeout_secs} seconds"
            ));
        }
        Status::Ended => output.note("Python has ended"),
    }
    if ran.lost_state {
        output.note("Python was started again, so all variables are gone");
    }
    if !ran.files.is_empty() {
        let names = ran.files.iter().take(MAX_LISTED);
        let names: Vec<_> = names.map(|file| format!("{DATA}{}", file.path)).collect();
        let more = ran.files.len() - names.len();
        let mut note = format!("Files written: {}", names.join(", "));
        if more > 0 {
            note = format!("{note} and {more} more");
        }
        output.note(&note);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_with_the_same_name_get_different_ones() {
        let mut attached = Attached::default();
        for (name, data) in [
            ("a.csv", "1"),
            ("a.csv", "2"),
            ("a.csv", "1"),
            ("b.csv", "1"),
            ("README", "1"),
            ("README", "2"),
        ] {
            attached.add_inline(name, data.into());
        }
        let names: Vec<_> = attached.files.iter().map(|file| &file.name[..]).collect();
        assert_eq!(
            names,
            ["a.csv", "a (2).csv", "b.csv", "README", "README (2)"]
        );
        let path = attached.path_of("a.csv", &sha256(b"2"));
        assert_eq!(path.as_deref(), Some("/mnt/data/a (2).csv"));
        assert_eq!(attached.path_of("a.csv", &sha256(b"3")), None);
    }
}
