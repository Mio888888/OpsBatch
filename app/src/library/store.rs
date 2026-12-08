//! Command / script / quick-action state (port of `stores/library.ts`). Every write reloads the affected list.

use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task};
use ops_library::{library as lib, quick_actions as qa};

use super::model::{CommandEntry, QuickActionEntry, ScriptEntry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryEvent {
    Loaded,
}

#[derive(Default)]
pub struct LibraryStore {
    pub commands: Vec<CommandEntry>,
    pub scripts: Vec<ScriptEntry>,
    pub actions: Vec<QuickActionEntry>,
    pub commands_rev: u64,
    pub scripts_rev: u64,
    pub actions_rev: u64,
    commands_seq: u64,
    scripts_seq: u64,
    actions_seq: u64,
}

impl EventEmitter<LibraryEvent> for LibraryStore {}

pub struct LibraryHandle(pub Entity<LibraryStore>);
impl Global for LibraryHandle {}

pub fn library_store(cx: &App) -> Entity<LibraryStore> {
    cx.global::<LibraryHandle>().0.clone()
}

pub fn init(cx: &mut App) {
    let store = cx.new(|_| LibraryStore::default());
    cx.set_global(LibraryHandle(store));
}

type Db = ops_core::Core;

impl LibraryStore {
    pub fn load_commands(&mut self, cx: &mut Context<Self>) {
        self.commands_seq = self.commands_seq.wrapping_add(1);
        let seq = self.commands_seq;
        let core = crate::services::core(cx);
        cx.spawn(async move |this, cx| {
            let rows = ops_core::rt::run(async move { lib::list_commands(&core.db).await })
                .await
                .and_then(|r| r)
                .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.commands_seq != seq {
                    return;
                }
                this.commands = rows.iter().map(CommandEntry::from_row).collect();
                this.commands_rev = this.commands_rev.wrapping_add(1);
                cx.emit(LibraryEvent::Loaded);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn load_scripts(&mut self, cx: &mut Context<Self>) {
        self.scripts_seq = self.scripts_seq.wrapping_add(1);
        let seq = self.scripts_seq;
        let core = crate::services::core(cx);
        cx.spawn(async move |this, cx| {
            let rows = ops_core::rt::run(async move { lib::list_scripts(&core.db).await })
                .await
                .and_then(|r| r)
                .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.scripts_seq != seq {
                    return;
                }
                this.scripts = rows.iter().map(ScriptEntry::from_row).collect();
                this.scripts_rev = this.scripts_rev.wrapping_add(1);
                cx.emit(LibraryEvent::Loaded);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn load_actions(&mut self, cx: &mut Context<Self>) {
        self.actions_seq = self.actions_seq.wrapping_add(1);
        let seq = self.actions_seq;
        let core = crate::services::core(cx);
        cx.spawn(async move |this, cx| {
            let rows = ops_core::rt::run(async move { qa::list_quick_actions(&core.db).await })
                .await
                .and_then(|r| r)
                .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.actions_seq != seq {
                    return;
                }
                this.actions = rows.iter().map(QuickActionEntry::from_row).collect();
                this.actions_rev = this.actions_rev.wrapping_add(1);
                cx.emit(LibraryEvent::Loaded);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn load_all(&mut self, cx: &mut Context<Self>) {
        self.load_commands(cx);
        self.load_scripts(cx);
        self.load_actions(cx);
    }

    /// Run a write on the runtime, then reload with `reload`.
    fn write<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        reload: fn(&mut Self, &mut Context<Self>),
        op: impl FnOnce(
            Db,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<T, String>> + Send>,
        >,
    ) -> Task<Result<T, String>> {
        let core = crate::services::core(cx);
        let fut = op(core);
        cx.spawn(async move |this, cx| {
            let result = ops_core::rt::run(fut).await.and_then(|r| r);
            if result.is_ok() {
                let _ = this.update(cx, reload);
            }
            result
        })
    }

    // ---- commands ----

    pub fn add_command(
        &mut self,
        entry: CommandEntry,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let new = entry.to_new();
        self.write(cx, Self::load_commands, move |ctx| {
            Box::pin(async move { lib::add_command(&ctx.db, new).await })
        })
    }

    pub fn delete_command(
        &mut self,
        id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        self.write(cx, Self::load_commands, move |ctx| {
            Box::pin(async move { lib::delete_command(&ctx.db, id).await })
        })
    }

    pub fn toggle_star_command(
        &mut self,
        id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        self.write(cx, Self::load_commands, move |ctx| {
            Box::pin(async move { lib::toggle_star_command(&ctx.db, id).await })
        })
    }

    // ---- scripts ----

    pub fn add_script(
        &mut self,
        entry: ScriptEntry,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let new = entry.to_new();
        self.write(cx, Self::load_scripts, move |ctx| {
            Box::pin(async move { lib::add_script(&ctx.db, new).await })
        })
    }

    pub fn update_script(
        &mut self,
        entry: ScriptEntry,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let row = entry.to_row();
        self.write(cx, Self::load_scripts, move |ctx| {
            Box::pin(async move { lib::update_script(&ctx.db, row).await })
        })
    }

    pub fn delete_script(
        &mut self,
        id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        self.write(cx, Self::load_scripts, move |ctx| {
            Box::pin(async move { lib::delete_script(&ctx.db, id).await })
        })
    }

    pub fn toggle_star_script(
        &mut self,
        id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        self.write(cx, Self::load_scripts, move |ctx| {
            Box::pin(async move { lib::toggle_star_script(&ctx.db, id).await })
        })
    }

    pub fn save_script_version(
        &mut self,
        script_id: String,
        content: String,
        label: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let core = crate::services::core(cx);
        cx.spawn(async move |_, _| {
            ops_core::rt::run(async move {
                lib::save_script_version(&core.db, script_id, content, label).await
            })
            .await
            .and_then(|r| r)
        })
    }

    pub fn list_script_versions(
        &self,
        script_id: String,
        cx: &mut Context<Self>,
    ) -> Task<Vec<lib::ScriptVersion>> {
        let core = crate::services::core(cx);
        cx.spawn(async move |_, _| {
            ops_core::rt::run(async move { lib::list_script_versions(&core.db, script_id).await })
                .await
                .and_then(|r| r)
                .unwrap_or_default()
        })
    }

    // ---- quick actions ----

    pub fn add_action(
        &mut self,
        entry: QuickActionEntry,
        cx: &mut Context<Self>,
    ) -> Task<Result<String, String>> {
        let new = entry.to_new();
        self.write(cx, Self::load_actions, move |ctx| {
            Box::pin(async move { qa::add_quick_action(&ctx.db, new).await })
        })
    }

    pub fn update_action(
        &mut self,
        entry: QuickActionEntry,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let row = entry.to_row();
        self.write(cx, Self::load_actions, move |ctx| {
            Box::pin(async move { qa::update_quick_action(&ctx.db, row).await })
        })
    }

    pub fn delete_action(
        &mut self,
        id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        self.write(cx, Self::load_actions, move |ctx| {
            Box::pin(async move { qa::delete_quick_action(&ctx.db, id).await })
        })
    }
}
