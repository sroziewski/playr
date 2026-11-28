//! Thumbnails for the YouTube and Spotify windows, fetched on a few threads of their own and
//! shown as they arrive.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use eframe::egui;

use crate::browse::Rgb;

const THUMB_WORKERS: usize = 4;

pub enum Thumb {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

/// Thumbnails waiting to be fetched and the workers fetching them, under one lock: a worker
/// that finds the queue empty leaves in the same breath, so an id queued just then always has
/// a worker coming for it.
#[derive(Default)]
struct ThumbQueue {
    ids: VecDeque<(String, String)>,
    workers: usize,
}

type Fetched = (String, Result<Rgb, String>);

pub struct Thumbs {
    prefix: &'static str,
    fetch: fn(&str) -> Result<Rgb, String>,
    thumbs: HashMap<String, Thumb>,
    queue: Arc<Mutex<ThumbQueue>>,
    tx: Sender<Fetched>,
    rx: Receiver<Fetched>,
}

impl Thumbs {
    /// `prefix` names the textures; `fetch` downloads and decodes one picture.
    pub fn new(prefix: &'static str, fetch: fn(&str) -> Result<Rgb, String>) -> Self {
        let (tx, rx) = channel();
        Self { prefix, fetch, thumbs: HashMap::new(), queue: Arc::new(Mutex::new(ThumbQueue::default())), tx, rx }
    }

    pub fn get(&self, key: &str) -> Option<&Thumb> {
        self.thumbs.get(key)
    }

    /// Drops the thumbnails (and queued fetches) not in `keep`.
    pub fn retain(&mut self, keep: &HashSet<String>) {
        self.thumbs.retain(|id, _| keep.contains(id));
        self.queue.lock().unwrap().ids.retain(|(id, _)| keep.contains(id));
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((id, result)) = self.rx.try_recv() {
            // A thumbnail of a list pruned meanwhile is not wanted any more.
            if !self.thumbs.contains_key(&id) {
                continue;
            }
            let thumb = match result {
                Ok((w, h, rgb)) => {
                    let image = egui::ColorImage::from_rgb([w, h], &rgb);
                    Thumb::Ready(ctx.load_texture(format!("{}-{id}", self.prefix), image, egui::TextureOptions::LINEAR))
                }
                Err(_) => Thumb::Failed,
            };
            self.thumbs.insert(id, thumb);
        }
    }

    /// Starts fetching the picture at `url` for `key`, unless it is known or on its way.
    pub fn want(&mut self, ctx: &egui::Context, key: &str, url: &str) {
        if self.thumbs.contains_key(key) {
            return;
        }
        self.thumbs.insert(key.to_string(), Thumb::Loading);
        {
            let mut queue = self.queue.lock().unwrap();
            queue.ids.push_back((key.to_string(), url.to_string()));
            if queue.workers >= THUMB_WORKERS {
                return;
            }
            queue.workers += 1;
        }
        let (queue, tx, repaint, fetch) = (self.queue.clone(), self.tx.clone(), ctx.clone(), self.fetch);
        std::thread::spawn(move || {
            loop {
                let next = {
                    let mut q = queue.lock().unwrap();
                    let next = q.ids.pop_front();
                    if next.is_none() {
                        q.workers -= 1;
                    }
                    next
                };
                let Some((id, url)) = next else { return };
                // A decoder panic on a damaged picture must not take the worker's place with it.
                let result = std::panic::catch_unwind(|| fetch(&url)).unwrap_or_else(|_| Err("unreadable picture".into()));
                if tx.send((id, result)).is_err() {
                    queue.lock().unwrap().workers -= 1;
                    return;
                }
                repaint.request_repaint();
            }
        });
    }
}
