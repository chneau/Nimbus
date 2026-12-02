use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossbeam_channel::{Receiver, Sender, unbounded};

enum Slot {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

pub struct Images {
    rt: tokio::runtime::Handle,
    http: reqwest::Client,
    dir: PathBuf,
    slots: HashMap<String, Slot>,
    order: VecDeque<String>,
    tx: Sender<(String, Option<egui::ColorImage>)>,
    rx: Receiver<(String, Option<egui::ColorImage>)>,
    wake: Sender<()>,
    limit: Arc<tokio::sync::Semaphore>,
    writes: Arc<AtomicUsize>,
}

const MAX_SIDE: u32 = 360;
const MAX_SLOTS: usize = 64;
const MAX_IN_FLIGHT: usize = 12;

fn cache_name(url: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn decode(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width() > MAX_SIDE || img.height() > MAX_SIDE {
        img.thumbnail(MAX_SIDE, MAX_SIDE)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

impl Images {
    pub fn new(
        rt: tokio::runtime::Handle,
        http: reqwest::Client,
        dir: PathBuf,
        wake: Sender<()>,
    ) -> Self {
        let (tx, rx) = unbounded();
        let prune_dir = dir.clone();
        rt.spawn_blocking(move || crate::diagnostics::prune_image_cache(&prune_dir));
        Self {
            rt,
            http,
            dir,
            slots: HashMap::new(),
            order: VecDeque::new(),
            tx,
            rx,
            wake,
            limit: Arc::new(tokio::sync::Semaphore::new(6)),
            writes: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn touch(&mut self, url: &str) {
        if self.order.back().is_some_and(|u| u == url) {
            return;
        }
        if let Some(i) = self.order.iter().position(|u| u == url) {
            self.order.remove(i);
        }
        self.order.push_back(url.to_owned());
    }

    fn evict(&mut self) {
        while self.slots.len() > MAX_SLOTS {
            let Some(index) = self
                .order
                .iter()
                .position(|url| !matches!(self.slots.get(url), Some(Slot::Loading)))
            else {
                break;
            };
            let Some(url) = self.order.remove(index) else {
                break;
            };
            self.slots.remove(&url);
        }
    }

    pub fn waker(&self) -> Sender<()> {
        self.wake.clone()
    }

    pub fn prefetch(&mut self, url: &str) {
        if self.slots.contains_key(url) {
            return;
        }
        if self
            .slots
            .values()
            .filter(|slot| matches!(slot, Slot::Loading))
            .count()
            >= MAX_IN_FLIGHT
        {
            return;
        }
        self.slots.insert(url.to_owned(), Slot::Loading);
        self.touch(url);
        self.evict();
        let url = url.to_owned();
        let http = self.http.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        let dir = self.dir.clone();
        let path = self.dir.join(cache_name(&url));
        let limit = self.limit.clone();
        let writes = self.writes.clone();
        self.rt.spawn(async move {
            let _permit = limit.acquire().await;
            let bytes = match tokio::fs::read(&path).await {
                Ok(b) => Some(b),
                Err(_) => {
                    let fetched = async {
                        let r = http.get(&url).send().await.ok()?.error_for_status().ok()?;
                        r.bytes().await.ok().map(|b| b.to_vec())
                    }
                    .await;
                    if let Some(b) = &fetched {
                        if let Some(parent) = path.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        if tokio::fs::write(&path, b).await.is_ok()
                            && writes.fetch_add(1, Ordering::Relaxed).is_multiple_of(32)
                        {
                            let dir = dir.clone();
                            tokio::task::spawn_blocking(move || {
                                crate::diagnostics::prune_image_cache(&dir)
                            });
                        }
                    }
                    fetched
                }
            };
            let image = match bytes {
                Some(b) => tokio::task::spawn_blocking(move || decode(&b))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let _ = tx.send((url, image));
            let _ = wake.try_send(());
        });
    }

    pub fn get(&mut self, url: &str) -> Option<egui::TextureId> {
        let id = match self.slots.get(url) {
            Some(Slot::Ready(t)) => Some(t.id()),
            Some(_) => None,
            None => {
                self.prefetch(url);
                None
            }
        };
        if id.is_some() {
            self.touch(url);
        }
        id
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((url, img)) = self.rx.try_recv() {
            if !self.slots.contains_key(&url) {
                continue;
            }
            let slot = match img {
                Some(img) => Slot::Ready(ctx.load_texture(&url, img, egui::TextureOptions::LINEAR)),
                None => Slot::Failed,
            };
            let ready = matches!(slot, Slot::Ready(_));
            self.slots.insert(url.clone(), slot);
            if ready {
                self.touch(&url);
            }
            self.evict();
        }
    }
}

pub fn qr_texture(ctx: &egui::Context, text: &str) -> Option<egui::TextureHandle> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let width = code.width();
    let quiet = 2;
    let scale = 6;
    let side = (width + quiet * 2) * scale;
    let colors = code.to_colors();
    let mut pixels = vec![egui::Color32::WHITE; side * side];
    for y in 0..width {
        for x in 0..width {
            if colors[y * width + x] == qrcode::Color::Dark {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = (x + quiet) * scale + dx;
                        let py = (y + quiet) * scale + dy;
                        pixels[py * side + px] = egui::Color32::BLACK;
                    }
                }
            }
        }
    }
    let img = egui::ColorImage::new([side, side], pixels);
    Some(ctx.load_texture("login-qr", img, egui::TextureOptions::NEAREST))
}
