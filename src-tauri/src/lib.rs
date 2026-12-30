mod ai_commit_message;
mod ai_description;
mod ai_judge;
mod ai_provider;
mod ai_terminal;
mod app_db;
mod app_media;
mod app_net;
mod app_ws;
mod app_subwindow;
mod app_audio;
mod app_scheduler;
mod app_fs;
mod app_grant;
mod app_instance;
mod app_manifest;
mod archive_db;
mod artifact_export;
mod artifact_comments;
mod artifact_lock;
mod artifact_url;
mod claude_plugin;
mod codex_session;
mod claude_plugin_skills;
mod event_db;
mod event_delivery;
mod fs_watcher;
mod git_worktree;
mod home_skills;
mod ide_launcher;
mod job_object;
mod main_thread_watch;
pub mod mcp_server;
mod process_utils;
mod prompt_parser;
mod pty_manager;
mod pty_tap;
mod report_db;
mod settings;
mod system_metrics;
mod task_db;
mod task_executor;
#[cfg(target_os = "windows")]
mod taskbar_overlay;
mod terminal_session;
mod web_viewer;
mod webview_proc_stats;

#[cfg(target_os = "windows")]
mod acrylic;

#[cfg(target_os = "windows")]
mod redirection_guard;

use fs_watcher::FsWatcherManager;
use process_utils::WorktreeRemoveManager;
use pty_manager::{AiAgentChangedPayload, PtyManager};
use settings::{AppSettings, SettingsManager};
use system_metrics::SystemMetricsState;
use tauri::{Emitter, Listener, Manager, State};
use tauri_plugin_log::{RotationStrategy, Target, TargetKind, TimezoneStrategy};

/// パスコンポーネントに `..`、絶対パス区切り文字、NULバイトが含まれていないか検証する
pub(crate) fn validate_path_component(s: &str) -> Result<(), String> {
    if s.contains("..") || s.contains('/') || s.contains('\\') || s.contains('\0') || s.contains(':') {
        return Err(format!("不正なパス文字が含まれています: {}", s));
    }
    Ok(())
}

/// SQL の `LIKE` パターンに埋め込む前にワイルドカードを無効化する。
///
/// 検索語にはブランチ名（`feature_182` など）が普通に入ってくるので、`_`（任意の1文字）
/// や `%` をそのまま渡すと過剰ヒットする。呼び出し側は `LIKE ? ESCAPE '\'` と組にすること。
pub(crate) fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `artifacts_dir` の AppHandle 非依存版。`data_dir` は `app_data_dir()` 相当。
/// web_viewer からも同じロジックで呼べるようにここへ切り出している。
pub(crate) fn artifacts_dir_in(
    data_dir: &std::path::Path,
    worktree_id: &str,
) -> Result<std::path::PathBuf, String> {
    validate_path_component(worktree_id)?;
    Ok(data_dir.join("artifacts").join(worktree_id))
}

pub(crate) fn artifacts_dir(
    app_handle: &tauri::AppHandle,
    worktree_id: &str,
) -> Result<std::path::PathBuf, String> {
    let data_dir = app_handle.path().app_data_dir().map_err(|e| e.to_string())?;
    artifacts_dir_in(&data_dir, worktree_id)
}

/// リポジトリ ID（＝リポジトリの絶対パス）を SHA-256 の先頭 128bit（32桁の hex）に
/// 変換してディレクトリ名にする。
/// base64 だと元パス長の 4/3 倍になり、深いパスで Windows の 255 文字上限を超えて
/// `create_dir_all` が失敗するため、長さが元パスに依存しないハッシュを使う。
/// hex なのでパス区切りやドライブレターの `:` を含まない。
///
/// web_viewer の URL セグメントとしても使う（リポジトリ ID そのものは絶対パスで
/// URL に載せられないため）。
pub(crate) fn repo_artifacts_key(repository_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(repository_id.as_bytes());
    digest.iter().take(16).fold(String::new(), |mut acc, b| {
        use std::fmt::Write;
        let _ = write!(acc, "{:02x}", b);
        acc
    })
}

/// `repo_artifacts_dir` の AppHandle 非依存版。
pub(crate) fn repo_artifacts_dir_in(
    data_dir: &std::path::Path,
    repository_id: &str,
) -> Result<std::path::PathBuf, String> {
    let encoded = repo_artifacts_key(repository_id);
    // hex は理論上安全だが、ディレクトリ名として使う以上ここでも検証する
    validate_path_component(&encoded)?;
    Ok(data_dir.join("repo-artifacts").join(encoded))
}

fn repo_artifacts_dir(
    app_handle: &tauri::AppHandle,
    repository_id: &str,
) -> Result<std::path::PathBuf, String> {
    let data_dir = app_handle.path().app_data_dir().map_err(|e| e.to_string())?;
    repo_artifacts_dir_in(&data_dir, repository_id)
}

// ─── PTY コマンド ────────────────────────────────────────────────────────────

#[tauri::command]
async fn pty_spawn(
    window: tauri::Window,
    app_handle: tauri::AppHandle,
    state: State<'_, PtyManager>,
    rows: u16,
    cols: u16,
    shell: Option<String>,
    cwd: Option<String>,
    terminal_id: Option<String>,
) -> Result<u32, String> {
    log::debug!("[Terminal] cmd::pty_spawn rows={} cols={} shell={:?} cwd={:?}", rows, cols, shell, cwd);
    // インスタンス専用 AI ターミナル: host が予約した terminal_id だけを、メインウィンドウからのみ受理する。
    // 予約は一回限りで、cwd は予約時に host が解決したものを強制する（フロントの申告は使わない）。
    let mut cwd = cwd;
    if let Some(tid) = terminal_id.as_deref() {
        if window.label() != "main" {
            return Err("terminal_id を指定した pty_spawn はメインウィンドウからのみ呼べます".to_string());
        }
        cwd = Some(ai_terminal::take_reservation(&app_handle, tid)?);
    }
    // ConPTY 生成 + プロセス spawn はブロッキング I/O のため spawn_blocking で実行し、
    // 同期コマンドとしてメインスレッド (WebView2 UI スレッド) を塞がないようにする。
    let manager = state.inner().clone();
    let app_for_bind = app_handle.clone();
    let reserved = terminal_id.clone();
    let spawned = tauri::async_runtime::spawn_blocking(move || {
        manager.spawn(app_handle, rows, cols, shell, cwd, reserved)
    })
    .await
    .map_err(|e| format!("spawn_blocking join error: {}", e))?;
    let Some(tid) = terminal_id else { return spawned };
    // 紐付けは Rust だけで完結させる（所有の根拠にフロントの申告を使わない）
    match spawned {
        Ok(sid) if ai_terminal::bind(&app_for_bind, &tid, sid) => Ok(sid),
        Ok(sid) => {
            ai_terminal::kill_sessions(&app_for_bind, vec![sid], "ai-terminal-bind-failed");
            ai_terminal::cancel(&app_for_bind, &tid);
            Err("AI ターミナルの紐付けに失敗しました".to_string())
        }
        Err(e) => {
            ai_terminal::cancel(&app_for_bind, &tid);
            Err(e)
        }
    }
}

// pty_write は enqueue のみで非ブロッキング (実 I/O はセッション毎の writer スレッド)。
// 同期コマンドのままにすることで、メインスレッド上の実行順 = チャネル投入順となり
// キー入力の順序が保証される (async 化すると並列実行で順序が壊れうる)。
#[tauri::command]
fn pty_write(state: State<PtyManager>, session_id: u32, data: Vec<u8>) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::PtyWrite);
    state.write(session_id, data)
}

/// 自動承認の Enter だけが通る、セッション書き込みロック付きの write（#215）。
///
/// `pty_write` は**同期のまま**にしておく必要がある（上のコメント参照。async 化すると
/// 並列実行でキー入力の順序が壊れる）。一方 `oretachi_answer_prompt` は
/// 「画面の fingerprint を照合 → 矢印を送る → CR で確定」を不可分に行う前提で、
/// その区間に別の CR が割り込むと**移動途中の `❯` が指す選択肢**（許可ダイアログなら
/// `2. Yes, and don't ask again` = 以後の無条件承認）を確定させてしまう。
///
/// 人のキー入力は塞ぎたくないので `pty_write` は触らず、**自動承認の Enter だけ**を
/// この経路へ寄せる。単発キーなので順序の保証は不要で、待たされても体感に影響しない。
#[tauri::command]
async fn pty_write_locked(state: State<'_, PtyManager>, session_id: u32, data: Vec<u8>) -> Result<(), String> {
    let lock = crate::mcp_server::session_write_lock(session_id);
    let _guard = lock.lock().await;
    state.write(session_id, data)
}

#[tauri::command]
async fn pty_resize(state: State<'_, PtyManager>, session_id: u32, rows: u16, cols: u16) -> Result<(), String> {
    log::debug!("[Terminal] cmd::pty_resize session_id={} rows={} cols={}", session_id, rows, cols);
    // ConPTY の resize は conhost への RPC でブロックしうるため spawn_blocking で実行
    let manager = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || manager.resize(session_id, rows, cols))
        .await
        .map_err(|e| format!("spawn_blocking join error: {}", e))?
}

#[tauri::command]
async fn pty_kill(state: State<'_, PtyManager>, session_id: u32) -> Result<(), String> {
    log::info!("[Terminal] cmd::pty_kill session_id={} source=webview-invoke", session_id);
    // taskkill /F /T は数秒かかることがあるため spawn_blocking で実行
    let manager = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || manager.kill(session_id, "webview-invoke"))
        .await
        .map_err(|e| format!("spawn_blocking join error: {}", e))?
}

#[tauri::command]
fn pty_set_ai_agent(
    app_handle: tauri::AppHandle,
    state: State<PtyManager>,
    session_id: u32,
    is_agent: bool,
) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::PtySetAiAgent);
    state.set_ai_agent(session_id, is_agent)?;
    let mut sessions = std::collections::HashMap::new();
    sessions.insert(session_id, pty_manager::AiAgentInfo {
        is_agent,
        agent_name: None,
        session_id: None,
    });
    let _ = app_handle.emit("pty-ai-agent-changed", AiAgentChangedPayload { sessions });
    Ok(())
}

#[tauri::command]
fn pty_is_ai_agent(state: State<PtyManager>, session_id: u32) -> Result<bool, String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::PtyIsAiAgent);
    state.is_ai_agent(session_id)
}

// ─── 設定コマンド ────────────────────────────────────────────────────────────

#[tauri::command]
fn get_settings(state: State<SettingsManager>) -> AppSettings {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::GetSettings);
    state.get()
}

#[tauri::command]
fn save_settings(
    window: tauri::Window,
    state: State<SettingsManager>,
    settings: AppSettings,
) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::SaveSettings);
    // ウィンドウラベルを添えるのは、どのウィンドウの保存が worktrees を減らしたかを
    // ログから追えるようにするため（`SettingsManager::save_from` の doc 参照）。
    state.save_from(window.label(), settings)
}

#[tauri::command]
fn apply_acrylic_effect(app_handle: tauri::AppHandle, r: u8, g: u8, b: u8, a: u8) {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::ApplyAcrylic);
    #[cfg(target_os = "windows")]
    {
        for (label, window) in app_handle.webview_windows() {
            // アプリのウィンドウ（appinst-*）には掛けない。透明なサブウィンドウが、透明ではなく
            // ぼかし（Windows 10 は ACCENT_ENABLE_BLURBEHIND）になってしまう
            if label.starts_with(app_instance::LABEL_PREFIX) {
                continue;
            }
            if let Ok(hwnd) = window.hwnd() {
                acrylic::setup(hwnd.0, r, g, b, a);
            }
        }
    }
    let _ = (app_handle, r, g, b, a);
}

// ─── Git コマンド ─────────────────────────────────────────────────────────────

async fn run_git<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("task join error: {}", e))?
}

#[tauri::command]
async fn git_validate_repo(path: String) -> Result<bool, String> {
    run_git(move || git_worktree::validate_repo(&path)).await
}

/// リポジトリ登録用に、選択されたパスをリポジトリのルートへ正規化する。
#[tauri::command]
async fn git_repo_root(path: String) -> Result<String, String> {
    run_git(move || git_worktree::repo_root(&path)).await
}

#[tauri::command]
async fn git_pull(repo_path: String) -> Result<(), String> {
    run_git(move || git_worktree::git_pull(&repo_path)).await
}

#[tauri::command]
async fn git_worktree_add(
    app_handle: tauri::AppHandle,
    repo_path: String,
    worktree_path: String,
    branch_name: String,
    source_branch: Option<String>,
) -> Result<bool, String> {
    let bn = branch_name.clone();
    let result = run_git(move || git_worktree::worktree_add(&repo_path, &worktree_path, &branch_name, source_branch.as_deref())).await?;
    if let Some(pool) = app_handle.try_state::<report_db::ReportPool>() {
        let _ = report_db::insert(&pool.0, "worktree_change:add", &bn).await;
    }
    Ok(result)
}

#[tauri::command]
async fn git_worktree_remove(
    app_handle: tauri::AppHandle,
    pty_manager: State<'_, PtyManager>,
    remove_manager: State<'_, WorktreeRemoveManager>,
    repo_path: String,
    worktree_path: String,
) -> Result<(), String> {
    // 削除対象ディレクトリをcwdとして掴んでいるPTYセッションを先にkill
    // (taskkill 最大10秒 + watcher join を含むため tokio ワーカーを塞がないよう spawn_blocking)
    let killed = {
        let manager = pty_manager.inner().clone();
        let dir = worktree_path.clone();
        tauri::async_runtime::spawn_blocking(move || manager.kill_sessions_in_dir(&dir))
            .await
            .map_err(|e| format!("spawn_blocking join error: {}", e))?
    };
    if killed > 0 {
        // プロセスが完全に終了してファイルハンドルを解放するまで待機
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // NtAPI による外部プロセスkillは worktree_remove_persistent の Phase 2 ループ内で実行する。
    // ここで呼ぶと git がパスを正規のワークツリーと確認する前にプロセスをkillしてしまい、
    // 不正なパスを渡された場合に無関係なプロセスを終了するリスクがある。

    let cancel_flag = remove_manager.create_cancel_flag(&worktree_path);
    let wp = worktree_path.clone();
    let wp2 = worktree_path.clone();
    let ah = app_handle.clone();

    let result = tokio::task::spawn_blocking(move || {
        git_worktree::worktree_remove_persistent(
            &repo_path,
            &worktree_path,
            cancel_flag,
            Some(&|| {
                let _ = ah.emit(
                    "worktree-remove-retrying",
                    serde_json::json!({ "worktreePath": wp2 }),
                );
            }),
        )
    })
    .await
    .map_err(|e| format!("task join error: {}", e))?;

    remove_manager.remove(&wp);

    // キャンセルはエラーとして伝播（フロントエンドで特別処理）
    result?;

    if let Some(pool) = app_handle.try_state::<report_db::ReportPool>() {
        let _ = report_db::insert(&pool.0, "worktree_change:remove", &wp).await;
    }
    Ok(())
}

#[tauri::command]
fn cancel_worktree_remove(
    remove_manager: State<'_, WorktreeRemoveManager>,
    worktree_path: String,
) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::CancelWorktreeRemove);
    if remove_manager.cancel(&worktree_path) {
        Ok(())
    } else {
        // すでに完了または存在しない場合は無視
        Ok(())
    }
}

#[tauri::command]
async fn git_list_branches(repo_path: String) -> Result<Vec<String>, String> {
    run_git(move || git_worktree::list_branches(&repo_path)).await
}

#[tauri::command]
async fn detect_package_manager(repo_path: String) -> Result<Vec<String>, String> {
    run_git(move || git_worktree::detect_package_manager(&repo_path)).await
}

#[tauri::command]
async fn read_gitignore(repo_path: String) -> Result<Vec<String>, String> {
    run_git(move || git_worktree::read_gitignore(&repo_path)).await
}

#[tauri::command]
async fn detect_tsbuildinfo_files(repo_path: String) -> Result<Vec<String>, String> {
    run_git(move || git_worktree::detect_tsbuildinfo_files(&repo_path)).await
}

#[tauri::command]
async fn copy_gitignore_targets(
    repo_path: String,
    worktree_path: String,
    targets: Vec<String>,
) -> Result<u32, String> {
    run_git(move || git_worktree::copy_gitignore_targets(&repo_path, &worktree_path, targets)).await
}

#[tauri::command]
async fn write_claude_plugin_config(
    app_handle: tauri::AppHandle,
    worktree_path: String,
    worktree_name: String,
    hooks: Vec<crate::settings::NotificationHookEntry>,
) -> Result<(), String> {
    let marketplace_dir = claude_plugin::marketplace_dir(&app_handle)?
        .to_string_lossy()
        .replace('\\', "/");
    run_git(move || {
        claude_plugin::write_plugin_config(&worktree_path, &worktree_name, hooks, &marketplace_dir)
    })
    .await
}

/// ホームワークツリーの `.claude/` を用意する。
/// 1. settings.local.json に oretachi プラグイン設定を書く（MCP ツールを使えるようにするため必須）
/// 2. `.claude/skills/` に同梱スキルをシードとして書き出す
///    （`overwrite == false` なら既存ファイルは温存し、ユーザーの編集を壊さない）
///
/// 戻り値は書き出したスキルファイル数。
#[tauri::command]
async fn setup_home_claude_dir(
    app_handle: tauri::AppHandle,
    home_path: String,
    overwrite: bool,
) -> Result<usize, String> {
    if home_path.trim().is_empty() {
        return Err("ワークツリー追加先ディレクトリが未設定です".to_string());
    }
    let marketplace_dir = claude_plugin::marketplace_dir(&app_handle)?
        .to_string_lossy()
        .replace('\\', "/");
    run_git(move || {
        claude_plugin::write_plugin_config(&home_path, "home", Vec::new(), &marketplace_dir)?;
        home_skills::write_home_skill_files(&home_path, overwrite)
    })
    .await
}

/// ホームに注入する管理エージェントプロンプトの既定値。設定画面のプレースホルダ表示用。
#[tauri::command]
fn get_default_home_agent_prompt() -> String {
    home_skills::DEFAULT_HOME_AGENT_PROMPT.to_string()
}

#[tauri::command]
async fn copy_claude_session_data(
    source_worktree_path: String,
    target_worktree_path: String,
) -> Result<u32, String> {
    run_git(move || {
        git_worktree::copy_claude_session_data(&source_worktree_path, &target_worktree_path)
    })
    .await
}

#[tauri::command]
async fn copy_working_changes(
    source_path: String,
    target_path: String,
) -> Result<u32, String> {
    run_git(move || git_worktree::copy_working_changes(&source_path, &target_path)).await
}

#[tauri::command]
async fn git_merge_branch(
    repo_path: String,
    source_branch: String,
    target_branch: String,
) -> Result<(), String> {
    run_git(move || git_worktree::merge_branch(&repo_path, &source_branch, &target_branch)).await
}

#[tauri::command]
/// ブランチを削除する。戻り値 false は「既に存在しなかったためスキップ」を表す（エラーではない）
async fn git_delete_branch(repo_path: String, branch_name: String, force: bool) -> Result<bool, String> {
    run_git(move || git_worktree::delete_branch(&repo_path, &branch_name, force)).await
}

/// ワークツリーがチェックアウトしているブランチ名（detached HEAD の場合は null）
#[tauri::command]
async fn git_worktree_current_branch(worktree_path: String) -> Result<Option<String>, String> {
    run_git(move || Ok::<_, String>(git_worktree::current_branch(&worktree_path))).await
}

#[tauri::command]
async fn git_worktree_restore(repo_path: String, worktree_path: String, branch_name: String) -> Result<(), String> {
    run_git(move || git_worktree::worktree_restore(&repo_path, &worktree_path, &branch_name)).await
}

// ─── コードレビュー用 Git コマンド ────────────────────────────────────────────

#[tauri::command]
async fn git_list_files(repo_path: String) -> Result<Vec<String>, String> {
    run_git(move || git_worktree::list_quick_open_files(&repo_path)).await
}

#[tauri::command]
async fn list_dir_entries(
    repo_path: String,
    rel_path: String,
) -> Result<Vec<git_worktree::DirEntry>, String> {
    run_git(move || git_worktree::list_dir_entries(&repo_path, &rel_path)).await
}

#[tauri::command]
async fn git_read_file(
    repo_path: String,
    file_path: String,
    revision: Option<String>,
) -> Result<String, String> {
    run_git(move || {
        git_worktree::read_file_content(&repo_path, &file_path, revision.as_deref())
    })
    .await
}

#[tauri::command]
async fn git_get_merge_message(repo_path: String) -> Result<Option<String>, String> {
    run_git(move || git_worktree::get_merge_message(&repo_path)).await
}

#[tauri::command]
async fn git_get_status(repo_path: String) -> Result<Vec<git_worktree::GitStatusEntry>, String> {
    run_git(move || git_worktree::get_status(&repo_path)).await
}

#[tauri::command]
async fn git_get_file_diff(
    repo_path: String,
    file_path: String,
    staged: bool,
) -> Result<git_worktree::FileDiff, String> {
    run_git(move || git_worktree::get_file_diff(&repo_path, &file_path, staged)).await
}

#[tauri::command]
async fn git_get_log(
    repo_path: String,
    skip: usize,
    limit: usize,
) -> Result<Vec<git_worktree::CommitEntry>, String> {
    run_git(move || git_worktree::get_log(&repo_path, skip, limit)).await
}

#[tauri::command]
async fn git_get_commit_files(
    repo_path: String,
    hash: String,
) -> Result<Vec<git_worktree::CommitFileEntry>, String> {
    run_git(move || git_worktree::get_commit_files(&repo_path, &hash)).await
}

#[tauri::command]
async fn git_get_commit_file_diff(
    repo_path: String,
    hash: String,
    file_path: String,
    old_file_path: Option<String>,
) -> Result<git_worktree::FileDiff, String> {
    run_git(move || git_worktree::get_commit_file_diff(&repo_path, &hash, &file_path, old_file_path.as_deref())).await
}

#[tauri::command]
async fn git_stage_all(repo_path: String) -> Result<(), String> {
    run_git(move || git_worktree::stage_all(&repo_path)).await
}

#[tauri::command]
async fn git_commit(repo_path: String, message: String) -> Result<String, String> {
    run_git(move || git_worktree::commit(&repo_path, &message)).await
}

// ─── IDE / AI エージェントコマンド ────────────────────────────────────────────

#[tauri::command]
fn detect_ides() -> Vec<ide_launcher::IdeInfo> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::DetectIdes);
    ide_launcher::detect_ides()
}

#[tauri::command]
fn detect_ai_agents() -> Vec<ai_provider::AiAgentInfo> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::DetectAiAgents);
    ai_provider::detect_ai_agents()
}

/// メインウィンドウのタスクバーボタンにオーバーレイ（未確認通知の件数バッジ）を出す。
/// `rgba` が None ならオーバーレイを消す。`set_overlay_icon` は Windows 専用 API のため、
/// Windows 以外ではコンパイル対象から外し、何もせず `Ok(())` を返すスタブにしている。
#[cfg(not(target_os = "windows"))]
#[tauri::command]
fn set_taskbar_badge(_app: tauri::AppHandle, _rgba: Option<Vec<u8>>, _size: u32) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "windows")]
#[tauri::command]
fn set_taskbar_badge(app: tauri::AppHandle, rgba: Option<Vec<u8>>, size: u32) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::SetTaskbarBadge);
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };
    let icon = match rgba {
        Some(rgba) => {
            if rgba.len() as u64 != (size as u64) * (size as u64) * 4 {
                return Err(format!("invalid badge size: {} bytes for {}x{}", rgba.len(), size, size));
            }
            Some(taskbar_overlay::OverlayIcon { rgba, size })
        }
        None => None,
    };
    // Tauri の set_overlay_icon は UI スレッドで explorer に同期メッセージを送るため使わない
    // (explorer が詰まると UI スレッドごと止まる)。専用スレッドから設定する。
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    taskbar_overlay::set_overlay(hwnd.0 as isize, icon);
    Ok(())
}

#[tauri::command]
fn open_in_ide(command: String, path: String) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::OpenInIde);
    ide_launcher::open_in_ide(&command, &path)
}

#[tauri::command]
fn open_in_file_explorer(path: String) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::OpenInFileExplorer);
    ide_launcher::open_in_file_explorer(&path)
}

/// ログの出力先ディレクトリをOSのファイルマネージャで開く。
/// ディレクトリは tauri-plugin-log が起動時に作成するが、念のための防御的措置として
/// 開く前に `create_dir_all` しておく。
#[tauri::command]
fn open_log_dir(app_handle: tauri::AppHandle) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::OpenLogDir);
    let dir = app_handle
        .path()
        .app_log_dir()
        .map_err(|e| format!("ログディレクトリの取得に失敗しました: {}", e))?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("ログディレクトリの作成に失敗しました: {}", e))?;
    ide_launcher::open_in_file_explorer(&dir.to_string_lossy())
}

// ─── MCP コマンド ─────────────────────────────────────────────────────────────

#[tauri::command]
fn regenerate_mcp_api_key(app_handle: tauri::AppHandle) -> Result<String, String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::RegenerateMcpApiKey);
    let settings_manager = app_handle.state::<SettingsManager>();
    let mut settings = settings_manager.get();
    settings.mcp_api_key = settings::generate_api_key();
    let new_key = settings.mcp_api_key.clone();
    settings_manager.save(settings)?;
    Ok(new_key)
}

#[tauri::command]
fn get_mcp_status(state: State<mcp_server::McpServerManager>) -> mcp_server::McpStatus {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::GetMcpStatus);
    state.get_status()
}

/// アーティファクト Web 閲覧のトップページ(`/worktrees`)を開くための URL を作る(#341)。
///
/// `remote_access` が有効でも既定ブラウザは同一マシン上で開くので、常に `127.0.0.1` を使う
/// (LAN 経由の平文送信を避ける。停止条件でユーザー確認済み)。ポートは bind 後の実ポートを
/// 使う必要があるため、設定値ではなく `McpServerManager` の実行時ステータスから取る。
#[tauri::command]
fn get_artifact_web_viewer_url(
    mcp_state: State<mcp_server::McpServerManager>,
    settings_manager: State<SettingsManager>,
) -> Result<String, String> {
    let status = mcp_state.get_status();
    let port = status
        .port
        .filter(|_| status.running)
        .ok_or_else(|| "MCP サーバーが起動していません".to_string())?;
    let api_key = settings_manager.get().mcp_api_key;
    if api_key.is_empty() {
        return Err("MCP API key が未設定です".to_string());
    }
    let token = percent_encode_query_component(&api_key);
    Ok(format!("http://127.0.0.1:{}/worktrees?token={}", port, token))
}

/// `application/x-www-form-urlencoded` のクエリ値として安全な最小限のパーセントエンコード。
/// `mcp_api_key` は英数字のみ(`settings::generate_api_key`)なので通常は素通りするが、
/// 将来の生成方式変更や手動設定を考慮して防御的にエンコードする。
fn percent_encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[tauri::command]
async fn restart_mcp_server(app_handle: tauri::AppHandle) -> Result<mcp_server::McpStatus, String> {
    let manager = app_handle.state::<mcp_server::McpServerManager>();
    // 同時に複数の restart が走らないよう排他ロックを取得する
    let _lock = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        manager.acquire_restart_lock(),
    )
    .await
    .map_err(|_| "restart lock acquisition timed out".to_string())?;
    let (mcp_port, mcp_remote_access) = {
        let settings_manager = app_handle.state::<SettingsManager>();
        let s = settings_manager.get();
        (s.mcp_port, s.mcp_remote_access)
    };
    manager.stop_and_wait(std::time::Duration::from_secs(3)).await;
    mcp_server::start_mcp_server(app_handle.clone(), mcp_port, mcp_remote_access);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    Ok(manager.get_status())
}

/// ダウンロード済みだがまだインストールしていない更新。JS 側がセッション保存等の
/// 前処理を挟めるよう、ダウンロードとインストールをコマンド単位で分離するために保持する。
#[derive(Default)]
struct PendingUpdate(tokio::sync::Mutex<Option<(tauri_plugin_updater::Update, Vec<u8>)>>);

#[tauri::command]
async fn download_update(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_updater::UpdaterExt;

    // 自前の on_before_exit を設定した Updater を構築する。
    // プラグイン既定の on_before_exit (cleanup_before_exit) を踏襲しつつ、
    // KILL_ON_JOB_CLOSE 解除を追加する。これは Windows で ShellExecute による
    // インストーラ起動と process::exit(0) の「前」に走る (tauri-plugin-updater updater.rs)。
    // 既存実装は relaunch 後の prepare_for_relaunch で解除していたが、Windows では
    // downloadAndInstall 内で process::exit(0) され JS に戻らないため解除されず、
    // インストーラが Job の巻き込み終了で殺されてアップデートが起動しなかった。
    let app_hook = app.clone();
    let updater = app
        .updater_builder()
        .on_before_exit(move || {
            // Windows ではこの後 process::exit(0) され RunEvent::Exit のクリーンアップ
            // (PtyManager::kill_all_fast 等) が走らない。KILL_ON_JOB_CLOSE を解除すると
            // Job のセーフティネットも外れるため、解除の「前」に PTY 子プロセス
            // (ターミナル / AI エージェント) を明示 kill してオーファン化を防ぐ。
            app_hook
                .state::<PtyManager>()
                .kill_all_fast("update-before-exit");
            app_hook.cleanup_before_exit();
            job_object::release_kill_on_close();
        })
        .build()
        .map_err(|e| e.to_string())?;

    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(false); // 更新なし
    };

    let bytes = update
        .download(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;

    let state = app.state::<PendingUpdate>();
    *state.0.lock().await = Some((update, bytes));
    Ok(true)
}

#[tauri::command]
async fn install_downloaded_update(app: tauri::AppHandle) -> Result<(), String> {
    // download_update で確認・ダウンロード済みの更新を取り出す。JS 側は
    // download_update が true を返した後にのみこのコマンドを呼ぶ想定。
    let state = app.state::<PendingUpdate>();
    let pending = state.0.lock().await.take();
    let Some((update, bytes)) = pending else {
        return Err("no downloaded update to install".to_string());
    };

    // install() は Windows では成功時に on_before_exit→process::exit(0) され戻らない。
    // 失敗 (extract 失敗等、インストーラ起動前) 時のみ Err を返す。ここで MCP を止めて
    // しまうと install 失敗時に MCP が落ちたまま残るため、MCP の停止は install 後
    // （= 非 Windows の成功パスでのみ到達）に行う。
    update.install(bytes).map_err(|e| e.to_string())?;

    // 非 Windows（mac 等）のみ到達。restart() 前に MCP を停止してポート競合を避け、
    // その後明示再起動する。restart() は `!` を返す。
    {
        let mcp = app.state::<mcp_server::McpServerManager>();
        let _lock = mcp.acquire_restart_lock().await;
        mcp.stop_and_wait(std::time::Duration::from_secs(3)).await;
    }
    app.restart();
}

// ─── アーティファクトコマンド ─────────────────────────────────────────────────

/// ワークツリーのアーティファクト一覧を読む本体。`list_artifacts`（Tauri コマンド）と
/// web_viewer の `GET /api/worktrees/{id}/artifacts` の両方から呼ぶ。
/// 1 件でも壊れていれば全体を Err にする（`list_repo_artifacts_in_dir` とは非対称。
/// こちらは恒久保存領域ではなくその場の作業成果物なので、既存の挙動を変えない）。
pub(crate) fn list_artifacts_in_dir(dir: &std::path::Path) -> Result<Vec<serde_json::Value>, String> {
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut artifacts = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let val: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            artifacts.push(val);
        }
    }
    // updated_at 降順でソート
    artifacts.sort_by(|a, b| {
        let a_time = a.get("updated_at").and_then(|v| v.as_u64()).unwrap_or(0);
        let b_time = b.get("updated_at").and_then(|v| v.as_u64()).unwrap_or(0);
        b_time.cmp(&a_time)
    });
    Ok(artifacts)
}

#[tauri::command]
async fn list_artifacts(
    app_handle: tauri::AppHandle,
    worktree_id: String,
) -> Result<Vec<serde_json::Value>, String> {
    let dir = artifacts_dir(&app_handle, &worktree_id)?;
    tokio::task::spawn_blocking(move || list_artifacts_in_dir(&dir))
        .await
        .map_err(|e| format!("task join error: {}", e))?
}

/// 単体アーティファクトの本体 JSON を文字列のまま読む本体。`read_artifact` /
/// `read_repo_artifact`（Tauri コマンド）と web_viewer の read エンドポイントから呼ぶ。
pub(crate) fn read_artifact_in_dir(
    dir: &std::path::Path,
    artifact_id: &str,
) -> Result<String, String> {
    validate_path_component(artifact_id)?;
    let artifact_path = dir.join(format!("{}.json", artifact_id));
    std::fs::read_to_string(&artifact_path).map_err(|e| e.to_string())
}

#[tauri::command]
async fn read_artifact(
    app_handle: tauri::AppHandle,
    worktree_id: String,
    artifact_id: String,
) -> Result<String, String> {
    let dir = artifacts_dir(&app_handle, &worktree_id)?;
    tokio::task::spawn_blocking(move || read_artifact_in_dir(&dir, &artifact_id))
        .await
        .map_err(|e| format!("task join error: {}", e))?
}

#[tauri::command]
async fn delete_artifacts(app_handle: tauri::AppHandle, worktree_id: String) -> Result<(), String> {
    let dir = artifacts_dir(&app_handle, &worktree_id)?;
    let deleted = tokio::task::spawn_blocking(move || {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
            Ok::<bool, String>(true)
        } else {
            Ok(false)
        }
    })
    .await
    .map_err(|e| format!("task join error: {}", e))??;
    // ワークツリーごと消える経路（クローズ / アーカイブ）。起動中のアプリを止め、承認も消す。
    // 残すと、同じ id で作り直す / インポートした別物が同じ権限セットで承認なしに起動してしまう
    app_instance::on_worktree_artifacts_deleted(&app_handle, &worktree_id).await;
    if deleted {
        if let Some(pool) = app_handle.try_state::<report_db::ReportPool>() {
            let _ = report_db::insert(&pool.0, "artifact_change:delete", &worktree_id).await;
        }
    }
    Ok(())
}

/// ワークツリーのアーティファクトを 1 件だけ削除する（`delete_artifacts` はワークツリー丸ごと）。
/// 状態サイドカーは本体に従属するので一緒に消す。
#[tauri::command]
async fn delete_artifact(
    app_handle: tauri::AppHandle,
    worktree_id: String,
    artifact_id: String,
) -> Result<(), String> {
    validate_path_component(&artifact_id)?;
    let dir = artifacts_dir(&app_handle, &worktree_id)?;
    let artifact_path = dir.join(format!("{}.json", artifact_id));
    let state_path = artifact_state_path(&dir, &artifact_id);
    let deleted = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if !artifact_path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&artifact_path).map_err(|e| e.to_string())?;
        // サイドカーは無くても正常なので、消せなくても本体の削除は成功として扱う
        let _ = std::fs::remove_file(&state_path);
        Ok(true)
    })
    .await
    .map_err(|e| format!("task join error: {}", e))??;

    if deleted {
        // アプリなら起動中のインスタンスを止め、承認（grant）も消す（MCP の delete と同じ）
        app_instance::on_artifact_deleted(&app_handle, &worktree_id, &artifact_id).await;
        let _ = app_handle.emit(
            "artifact-changed",
            serde_json::json!({
                "worktreeId": worktree_id,
                "artifactId": artifact_id,
                "command": "delete",
            }),
        );
        if let Some(pool) = app_handle.try_state::<report_db::ReportPool>() {
            let _ = report_db::insert(&pool.0, "artifact_change:delete", &artifact_id).await;
        }
    }
    Ok(())
}

// ─── アーティファクト状態サイドカー ───────────────────────────────────────────
//
// AI が書く本体 `<id>.json` と、UI / 人が書く可変状態 `<id>.state` を物理的に分離する。
// MCP の `artifact command=create` は既存ファイルを読まずに本体を丸ごと組み立てて
// 上書きするため、本体 JSON に UI 側の状態を持たせると同じ ID で作り直したときに消える。
//
// 拡張子を `json` にしないのは、list_artifacts / list_repo_artifacts / search_artifact が
// 拡張子 json のファイルを全部アーティファクトのメタとしてパースするため
// （サイドカーが「壊れたアーティファクト」として一覧に出てしまう）。
//
// 中身はバージョン番号を持たないフラットな JSON オブジェクト。未知キーは読み飛ばし、
// 欠けたキーは既定値で補うため、後続の機能はキーを足すだけで済む。
// 既定値だけになったサイドカーはファイルごと削除してゴミを残さない。
const ARTIFACT_STATE_EXT: &str = "state";

/// サイドカーの read-modify-write を直列化するロック。
/// ピン止めボタンの連打で `pinned=true` / `pinned=false` が同時に走ると、後勝ちではなく
/// 「読んだ時点が両方とも空」になって lost update が起きるため、書き込み全体を排他する。
/// 更新は数十バイトのファイル 1 枚なので、スコープ単位ではなくグローバルで足りる。
static ARTIFACT_STATE_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// サイドカーの一時ファイル名を一意化する連番。
/// pid だけだと同一プロセス内の並行更新で同名になり、片方の rename が NotFound で落ちる。
static ARTIFACT_STATE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn artifact_state_path(dir: &std::path::Path, artifact_id: &str) -> std::path::PathBuf {
    dir.join(format!("{}.{}", artifact_id, ARTIFACT_STATE_EXT))
}

/// scope（"worktree" | "repository"）と ID からアーティファクト格納ディレクトリを解決する
pub(crate) fn artifact_scope_dir(
    app_handle: &tauri::AppHandle,
    scope: &str,
    scope_id: &str,
) -> Result<std::path::PathBuf, String> {
    match scope {
        "worktree" => artifacts_dir(app_handle, scope_id),
        "repository" => repo_artifacts_dir(app_handle, scope_id),
        other => Err(format!("不明なアーティファクトスコープです: {}", other)),
    }
}

/// スコープ内の状態サイドカーを `{ artifactId: state }` の形でまとめて返す。
#[tauri::command]
async fn list_artifact_states(
    app_handle: tauri::AppHandle,
    scope: String,
    scope_id: String,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let dir = artifact_scope_dir(&app_handle, &scope, &scope_id)?;
    tokio::task::spawn_blocking(move || {
        let mut states = serde_json::Map::new();
        if !dir.exists() {
            return Ok(states);
        }
        let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some(ARTIFACT_STATE_EXT) {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // サイドカーは補助情報なので、壊れていれば既定値扱いで黙って捨てる
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(val @ serde_json::Value::Object(_)) => {
                    states.insert(id.to_string(), val);
                }
                _ => {
                    log::warn!("[ArtifactState] 解析できないサイドカーを無視します: {:?}", path);
                }
            }
        }
        Ok(states)
    })
    .await
    .map_err(|e| format!("task join error: {}", e))?
}

/// サイドカーの read-modify-write を 1 か所へ集約する。
///
/// `mutate` は既存のサイドカー（無ければ空オブジェクト）を受け取り、書き込みたい姿へ
/// 書き換える。マージするのは、同じファイルへ `pinned` / `memory` と別々のキーが
/// 独立に書かれるため（丸ごと上書きすると他方が消える）。
/// 変更後が空になったらファイルごと削除して、既定値だけのゴミを残さない。
pub(crate) async fn update_artifact_state<F>(
    dir: std::path::PathBuf,
    artifact_id: &str,
    mutate: F,
) -> Result<(), String>
where
    F: FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<(), String>
        + Send
        + 'static,
{
    let path = artifact_state_path(&dir, artifact_id);
    let seq = ARTIFACT_STATE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // 拡張子が `state` にも `json` にもならないので、一覧にもサイドカー走査にも拾われない
    let tmp_name = format!(".{}.state.tmp-{}-{}", artifact_id, std::process::id(), seq);
    // 読み込み〜rename を丸ごと排他する
    let _write_guard = ARTIFACT_STATE_WRITE_LOCK.lock().await;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        // 壊れていたサイドカーは既定値（空）扱いで作り直す
        let mut obj = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|val| match val {
                serde_json::Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();

        mutate(&mut obj)?;

        if obj.is_empty() {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            };
        }

        let json =
            serde_json::to_string(&serde_json::Value::Object(obj)).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // 一時ファイルへ書いてから rename し、書き込み途中の壊れたサイドカーを残さない
        let tmp_path = dir.join(tmp_name);
        if let Err(e) = std::fs::write(&tmp_path, json) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        if let Err(e) = std::fs::rename(&tmp_path, &path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("task join error: {}", e))?
}

/// ピン止め状態を書き換える。ピン止めはスコープローカルで、転送では引き継がない。
#[tauri::command]
async fn set_artifact_pinned(
    app_handle: tauri::AppHandle,
    scope: String,
    scope_id: String,
    artifact_id: String,
    pinned: bool,
) -> Result<(), String> {
    validate_path_component(&artifact_id)?;
    let dir = artifact_scope_dir(&app_handle, &scope, &scope_id)?;
    update_artifact_state(dir, &artifact_id, move |obj| {
        if pinned {
            obj.insert("pinned".to_string(), serde_json::Value::Bool(true));
        } else {
            obj.remove("pinned");
        }
        Ok(())
    })
    .await
}

/// React アーティファクトのメモリー（フォーム入力などの復元用 JSON ストア）の上限。
/// 無制限だとフォームへ貼った巨大テキストがそのままサイドカーに載って肥大化する。
/// サイドカーは毎回全体を read-modify-write するため、書き込みコストの上限にもなる。
const ARTIFACT_MEMORY_MAX_BYTES: usize = 1024 * 1024;

/// 保存前のメモリーを検証して正規化する。
/// null / 未指定は「リセット」を意味する `None` へ落とす。
pub(crate) fn validate_artifact_memory(
    memory: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    // キーの追加だけで済むよう、格納形は JSON オブジェクトに限定する
    let memory = match memory {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(val @ serde_json::Value::Object(_)) => val,
        Some(_) => return Err("メモリーは JSON オブジェクトである必要があります".to_string()),
    };

    let size = serde_json::to_string(&memory)
        .map_err(|e| e.to_string())?
        .len();
    if size > ARTIFACT_MEMORY_MAX_BYTES {
        return Err(format!(
            "メモリーが上限を超えています: {} バイト（上限 {} バイト）",
            size, ARTIFACT_MEMORY_MAX_BYTES
        ));
    }
    Ok(Some(memory))
}

/// サイドカーから `memory` だけを取り出す。読めない / 壊れている / オブジェクトでない場合は None。
fn read_state_memory(path: &std::path::Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|val| match val {
            serde_json::Value::Object(mut map) => map.remove("memory"),
            _ => None,
        })
        .filter(|val| val.is_object())
}

/// アーティファクトのストア（サイドカーの `memory`）と最終更新時刻をまとめて読む。
/// MCP の `artifact_store command=read` の実体。ファイルが無い / 壊れている場合は
/// 「まだ何も書かれていない」と同じ扱いで `(None, 0)` を返す。
pub(crate) fn read_artifact_store(
    dir: &std::path::Path,
    artifact_id: &str,
) -> (Option<serde_json::Value>, u64) {
    // memory と updated_at は 1 回の読み込みから取り出す。2 回読むと、間に書き込みが
    // 挟まったときに「data は新しいのに updated_at は古い」ペアを返しうる
    let path = artifact_state_path(dir, artifact_id);
    let Some(serde_json::Value::Object(mut map)) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    else {
        return (None, 0);
    };
    let updated_at = map
        .get(ARTIFACT_MEMORY_UPDATED_AT_KEY)
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let memory = map.remove("memory").filter(|val| val.is_object());
    (memory, updated_at)
}

/// サイドカーの `memory` に添える最終更新時刻（epoch ミリ秒）のキー。
/// `artifact_store` の `expected_updated_at`（任意の楽観ロック）が突き合わせる先で、
/// キーが無い＝まだ一度も書かれていない状態は `0` とみなす。
pub(crate) const ARTIFACT_MEMORY_UPDATED_AT_KEY: &str = "memoryUpdatedAt";

/// サイドカーの `memory` を書き換える唯一の経路。
///
/// ビューアのブリッジ経由（`set_artifact_memory`）と MCP の `artifact_store` の両方が
/// ここを通る。両者が同じキーへ書くため、更新時刻の付け替えを 1 か所に寄せている。
///
/// `expected_updated_at` を渡すと、現在の `memoryUpdatedAt` と一致しない場合にエラーにする
/// （黙って踏み潰さないための任意チェック）。比較〜書き込みは
/// `update_artifact_state` のロック内で行うので、チェックと書き込みの間に割り込まれない。
///
/// 戻り値は書き込み後の `memoryUpdatedAt`（削除した場合は 0）。
pub(crate) async fn write_artifact_memory(
    dir: std::path::PathBuf,
    artifact_id: &str,
    memory: Option<serde_json::Value>,
    expected_updated_at: Option<u64>,
) -> Result<u64, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // 実際に採番した値をロックの外へ持ち出すための受け皿。
    // 採番は「既存値より必ず大きく」する必要があり、既存値はロック内でしか読めない
    let assigned = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let out = assigned.clone();
    update_artifact_state(dir, artifact_id, move |obj| {
        let actual = obj
            .get(ARTIFACT_MEMORY_UPDATED_AT_KEY)
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if let Some(expected) = expected_updated_at {
            if actual != expected {
                return Err(format!(
                    "ストアが他から更新されています（expected_updated_at={} / 現在={}）。read で読み直してから書き直してください",
                    expected, actual
                ));
            }
        }
        match memory {
            Some(val) => {
                // 時刻そのままだと、同一ミリ秒に 2 回書かれたとき値が進まない。
                // すると次の書き込みの expected_updated_at が「変わっていない」と
                // 誤判定して lost update を見逃すため、必ず既存値より進める
                let stamp = now.max(actual.saturating_add(1));
                obj.insert("memory".to_string(), val);
                obj.insert(
                    ARTIFACT_MEMORY_UPDATED_AT_KEY.to_string(),
                    serde_json::Value::from(stamp),
                );
                out.store(stamp, std::sync::atomic::Ordering::Relaxed);
            }
            None => {
                obj.remove("memory");
                obj.remove(ARTIFACT_MEMORY_UPDATED_AT_KEY);
                out.store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(())
    })
    .await?;
    Ok(assigned.load(std::sync::atomic::Ordering::Relaxed))
}

/// メモリーを書き換える唯一の実装。`memory` が null / 未指定ならキーごと削除する（＝リセット）。
/// ピン止めと違い、メモリーはアーティファクトの中身に属する状態なので転送では引き継ぐ。
///
/// Tauri コマンド（`set_artifact_memory`）と web_viewer（`POST .../memory`）の両方から呼ばれる。
/// 戻り値は書き込み後の `memoryUpdatedAt`。孤児サイドカーを削除しただけ（本体が既に無い）の
/// 場合は `None` を返す（この場合は状態変化を通知しない＝呼び出し元の判断に委ねる）。
pub(crate) async fn set_artifact_memory_in(
    dir: std::path::PathBuf,
    artifact_id: &str,
    memory: Option<serde_json::Value>,
) -> Result<Option<u64>, String> {
    validate_path_component(artifact_id)?;
    let memory = validate_artifact_memory(memory)?;

    // 本体が削除された後に debounce 済みの保存が着弾しても、孤児サイドカーを作らない。
    // 一覧走査（list_artifact_states）に本体の無い ID が現れると、以後どこからも
    // 消せないゴミになる。削除との間に TOCTOU は残るが、後始末が 1 回遅れるだけ。
    let orphan_dir = dir.clone();
    let orphan_id = artifact_id.to_string();
    // 戻り値: (本体が無い, アプリのマーカー付き)
    let (orphaned, is_app) = tokio::task::spawn_blocking(move || {
        let body = std::fs::read_to_string(orphan_dir.join(format!("{}.json", orphan_id)));
        let Ok(raw) = body else {
            if !orphan_dir.join(format!("{}.json", orphan_id)).exists() {
                let _ = std::fs::remove_file(artifact_state_path(&orphan_dir, &orphan_id));
                return (true, false);
            }
            // 存在するのに読めない（ロック中など）。マーカーを確認できないので塞ぐ側へ倒す
            return (false, true);
        };
        (false, app_manifest::raw_has_app_marker(&raw))
    })
    .await
    .map_err(|e| format!("task join error: {}", e))?;
    if orphaned {
        return Ok(None);
    }
    // アプリのメモリ書き込みは、ビューアの `saveMemory` / Web ビューアの `api_set_*_memory`
    // のどちらの経路からも拒否する（ここが両者の唯一の合流点）。manifest の maxBytes を
    // 必ず強制しないと、必須にした最大サイズが事実上の任意になるため。
    // アプリ自身のメモリ API は #371。MCP の `artifact_store` は承認済みの maxBytes を強制して通す
    if is_app {
        return Err(
            "このアーティファクトはアプリです。メモリはビューア / Web ビューアからは書き込めません（アプリのメモリ API か MCP の artifact_store を使います）"
                .to_string(),
        );
    }

    // ビューア自身の書き込みは表示中ロックの対象外（ロックが止めるのは MCP 由来だけ）。
    // 楽観ロックも掛けない: フォーム入力は debounce 済みの最新スナップショットを
    // まるごと送る後勝ちで良く、直列化は iframe 側の flush が担っている。
    write_artifact_memory(dir, artifact_id, memory, None)
        .await
        .map(Some)
}

/// メモリーを書き換える。`memory` が null / 未指定ならキーごと削除する（＝リセット）。
#[tauri::command]
async fn set_artifact_memory(
    app_handle: tauri::AppHandle,
    scope: String,
    scope_id: String,
    artifact_id: String,
    memory: Option<serde_json::Value>,
) -> Result<(), String> {
    let dir = artifact_scope_dir(&app_handle, &scope, &scope_id)?;
    set_artifact_memory_in(dir, &artifact_id, memory)
        .await
        .map(|_| ())?;

    // Tauri イベント(artifact-state-changed)は emit しない: このアプリ内の他ビューア
    // ウィンドウへ自分の書き込みをエコーする経路が無く、追加すると自己エコーになる。
    // Web 閲覧(SSE)だけはこの書き込みを知る手段が無いので、broadcast channel へ直接送る(#341)。
    if let Some(mcp_manager) = app_handle.try_state::<mcp_server::McpServerManager>() {
        let _ = mcp_manager
            .viewer_events_tx
            .send(web_viewer::ViewerEvent::state_changed(&scope, scope_id, artifact_id));
    }
    Ok(())
}

// ─── アーティファクト表示中ロック ─────────────────────────────────────────────
//
// 実行時の開閉状態は `artifact_lock::ArtifactOpenRegistry`（in-memory）が持つ。
// ここはビューアからの登録・解除の入口だけを提供する。

/// ビューアがハートビートを打つ間隔（ミリ秒）。
///
/// Chromium は非表示・最小化されたページのタイマーを間引く（長時間隠れると最大で
/// 1 分に 1 回まで落ちる）。ビューアを最小化しただけでロックが失効しては困るので、
/// この間隔が間引き後の 1 分へ引き伸ばされても `artifact_lock::LOCK_TTL`（3 分）に
/// 対して余裕があるよう決めている。
const ARTIFACT_LOCK_HEARTBEAT_MS: u64 = 30_000;

/// ビューアがハートビート間隔をハードコードせずに済むよう Rust 側の定数を渡す。
#[tauri::command]
fn artifact_lock_heartbeat_interval() -> u64 {
    ARTIFACT_LOCK_HEARTBEAT_MS
}

/// 「このウィンドウはこのアーティファクトを表示中」を登録・更新する（ハートビート兼用）。
/// 本体 JSON の `locked_while_open` が立っていないアーティファクトでも登録は通る
/// （ロックの判定は永続フラグとの AND なので、ここでは中身を読まない）。
#[tauri::command]
fn artifact_lock_touch(
    window: tauri::Window,
    registry: tauri::State<'_, artifact_lock::ArtifactOpenRegistry>,
    scope: String,
    scope_id: String,
    artifact_id: String,
) -> Result<(), String> {
    validate_path_component(&artifact_id)?;
    registry.touch(window.label(), &scope, &scope_id, &artifact_id);
    Ok(())
}

/// 表示をやめたことを登録する（ウィンドウを閉じる前・別のアーティファクトへ移る前）。
/// 取りこぼしても `WindowEvent::Destroyed` と TTL が後始末する。
#[tauri::command]
fn artifact_lock_release(
    window: tauri::Window,
    registry: tauri::State<'_, artifact_lock::ArtifactOpenRegistry>,
) -> Result<(), String> {
    registry.release_window(window.label());
    Ok(())
}

/// React アーティファクトのコードから oretachi の MCP ツールを呼ぶ。
///
/// アーティファクトの中身は AI 生成で、しかも他ワークツリーから転送されてくることがある。
/// 無制限に呼べると `oretachi_write_terminal` が任意コマンド実行と等価になるため、
/// ホワイトリストとスコープの強制は呼び出し先（`mcp_server::call_tool_for_artifact`）で行う。
/// ここが渡す `worktree_id` はアーティファクトの置き場所そのもので、
/// アーティファクト側からは指定できない。
///
/// 端末操作だけは「置き場所ワークツリーが宛先を購読している」場合に別ワークツリーへも通る
/// （#211）。判定も呼び出し先に閉じている。
#[tauri::command]
async fn artifact_call_mcp_tool(
    app_handle: tauri::AppHandle,
    scope: String,
    scope_id: String,
    artifact_id: String,
    tool: String,
    params: serde_json::Value,
) -> Result<String, String> {
    validate_path_component(&artifact_id)?;
    // リポジトリ保管庫のアーティファクトには紐づくワークツリーが無く、スコープを強制できない。
    // 転送元（source_worktree_id）を使うと、既に閉じたワークツリーの端末へ書き込む経路にも
    // なりかねないので許可しない。
    if scope != "worktree" {
        return Err(format!(
            "MCP ツール呼び出しはワークツリーのアーティファクトからのみ使えます（現在のスコープ: {}）",
            scope
        ));
    }
    mcp_server::call_tool_for_artifact(&app_handle, &scope_id, &artifact_id, &tool, params).await
}

// ─── リポジトリ・アーティファクトコマンド ─────────────────────────────────────
//
// ワークツリー削除で消える artifacts/<worktreeId>/ とは別に、リポジトリ単位の
// 恒久領域 repo-artifacts/<base64url(repositoryPath)>/ を持つ。

#[derive(serde::Serialize)]
struct CopyArtifactResult {
    /// "copied" | "exists"（"exists" は overwrite=false で衝突したとき）
    status: String,
    #[serde(rename = "repositoryId")]
    repository_id: String,
    #[serde(rename = "repositoryName")]
    repository_name: String,
}

/// ワークツリー ID から転送先リポジトリ（id, name）を解決する
fn resolve_worktree_repository(
    settings_manager: &SettingsManager,
    worktree_id: &str,
) -> Result<(String, String), String> {
    let settings = settings_manager.get();
    let worktree = settings
        .worktrees
        .iter()
        .find(|w| w.id == worktree_id)
        .ok_or_else(|| format!("ワークツリーが見つかりません: {}", worktree_id))?;
    let repo = settings
        .repositories
        .iter()
        .find(|r| r.id == worktree.repository_id)
        .ok_or_else(|| {
            format!(
                "リポジトリが登録されていません: {}",
                worktree.repository_id
            )
        })?;
    Ok((repo.id.clone(), repo.name.clone()))
}

/// リポジトリのアーティファクト一覧を返す。
/// 一覧・件数バッジ用途のため content / modules は落としてメタのみ返す。
/// 例外は URL アーティファクト（`text/uri-list`）で、content が URL 1 行しかなく
/// アイコン隣のドロップダウンがこの値を必要とするため落とさない。
/// リポジトリのアーティファクト一覧を読む本体。一覧・件数バッジ用途のため
/// content / modules は落としてメタのみ返す（例外は URL アーティファクトで、
/// content が URL 1 行しかなくアイコン隣のドロップダウンがこの値を必要とするため落とさない）。
/// 恒久保存領域なので、1 件壊れていても残りは必ず返す（全体を Err にしない）。
pub(crate) fn list_repo_artifacts_in_dir(dir: &std::path::Path) -> Vec<serde_json::Value> {
    if !dir.exists() {
        return vec![];
    }
    let mut artifacts = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("[RepoArtifact] ディレクトリ読み込み失敗: {:?}: {}", dir, e);
            return vec![];
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) => {
                log::warn!("[RepoArtifact] 読み込み失敗のためスキップ: {:?}: {}", path, e);
                continue;
            }
        };
        let mut val: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(val) => val,
            Err(e) => {
                log::warn!("[RepoArtifact] JSON 解析失敗のためスキップ: {:?}: {}", path, e);
                continue;
            }
        };
        if let Some(obj) = val.as_object_mut() {
            let is_url_artifact = obj.get("type").and_then(|v| v.as_str())
                == Some(artifact_url::URL_ARTIFACT_CONTENT_TYPE);
            if !is_url_artifact {
                obj.remove("content");
            }
            obj.remove("modules");
        }
        artifacts.push(val);
    }
    artifacts.sort_by(|a, b| {
        let a_time = a.get("updated_at").and_then(|v| v.as_u64()).unwrap_or(0);
        let b_time = b.get("updated_at").and_then(|v| v.as_u64()).unwrap_or(0);
        b_time.cmp(&a_time)
    });
    artifacts
}

#[tauri::command]
async fn list_repo_artifacts(
    app_handle: tauri::AppHandle,
    repository_id: String,
) -> Result<Vec<serde_json::Value>, String> {
    let dir = repo_artifacts_dir(&app_handle, &repository_id)?;
    tokio::task::spawn_blocking(move || list_repo_artifacts_in_dir(&dir))
        .await
        .map_err(|e| format!("task join error: {}", e))
}

#[tauri::command]
async fn read_repo_artifact(
    app_handle: tauri::AppHandle,
    repository_id: String,
    artifact_id: String,
) -> Result<String, String> {
    let dir = repo_artifacts_dir(&app_handle, &repository_id)?;
    tokio::task::spawn_blocking(move || read_artifact_in_dir(&dir, &artifact_id))
        .await
        .map_err(|e| format!("task join error: {}", e))?
}

/// ワークツリーのアーティファクトを、そのワークツリーの元リポジトリへコピーする。
/// 転送先はワークツリーから解決するため引数には取らない（誤転送の防止）。
#[tauri::command]
async fn copy_artifact_to_repository(
    app_handle: tauri::AppHandle,
    settings_manager: State<'_, SettingsManager>,
    worktree_id: String,
    artifact_id: String,
    overwrite: bool,
) -> Result<CopyArtifactResult, String> {
    validate_path_component(&artifact_id)?;
    let (repository_id, repository_name) =
        resolve_worktree_repository(&settings_manager, &worktree_id)?;

    let source_path =
        artifacts_dir(&app_handle, &worktree_id)?.join(format!("{}.json", artifact_id));
    let dest_dir = repo_artifacts_dir(&app_handle, &repository_id)?;
    let dest_path = dest_dir.join(format!("{}.json", artifact_id));

    let source_worktree_id = worktree_id.clone();
    let marker_content = repository_id.clone();
    let tmp_name = format!(".{}.tmp{}", artifact_id, std::process::id());
    let copied = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if dest_path.exists() && !overwrite {
            return Ok(false);
        }

        let raw = std::fs::read_to_string(&source_path)
            .map_err(|e| format!("アーティファクトの読み込みに失敗しました: {}", e))?;
        let mut val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| format!("アーティファクトの JSON 解析に失敗しました: {}", e))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "source_worktree_id".to_string(),
                serde_json::Value::String(source_worktree_id),
            );
        }
        let json = serde_json::to_string(&val).map_err(|e| e.to_string())?;

        std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
        // ディレクトリ名はハッシュなので、どのリポジトリのものか分かるよう元パスを残す。
        // 拡張子が json ではないため list_repo_artifacts の対象外。
        let marker_path = dest_dir.join("repository-path.txt");
        if !marker_path.exists() {
            let _ = std::fs::write(&marker_path, marker_content);
        }

        // 一時ファイルへ書いてから rename することで、書き込み途中の破損ファイルが残らないようにする
        let tmp_path = dest_dir.join(tmp_name);
        if let Err(e) = std::fs::write(&tmp_path, json) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("アーティファクトの書き込みに失敗しました: {}", e));
        }
        if let Err(e) = std::fs::rename(&tmp_path, &dest_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("アーティファクトの書き込みに失敗しました: {}", e));
        }
        Ok(true)
    })
    .await
    .map_err(|e| format!("task join error: {}", e))??;

    if !copied {
        return Ok(CopyArtifactResult {
            status: "exists".to_string(),
            repository_id,
            repository_name,
        });
    }

    // メモリー（フォーム入力などの復元用ストア）はアーティファクトの中身に属する状態なので
    // 転送でも引き継ぐ。一方ピン止めは転送先スコープのローカルな並び順なので引き継がず、
    // 転送先に既にある値をそのまま残す。
    let source_state_path =
        artifact_state_path(&artifacts_dir(&app_handle, &worktree_id)?, &artifact_id);
    let source_memory = tokio::task::spawn_blocking(move || read_state_memory(&source_state_path))
        .await
        .map_err(|e| format!("task join error: {}", e))?;

    // 本体を上書きしたので、転送先のメモリーも転送元に揃える（転送元に無ければ消す）。
    // `write_artifact_memory` を通すのは `memoryUpdatedAt` も一緒に付け替えるため
    // （直接 update_artifact_state すると「memory はあるのに stamp が無い / 古い」になる）
    let dest_state_dir = repo_artifacts_dir(&app_handle, &repository_id)?;
    if let Err(e) = write_artifact_memory(dest_state_dir, &artifact_id, source_memory, None).await
    {
        // サイドカーは補助情報。本体の転送は成功しているので、ここでは失敗させない
        log::warn!("[Artifact] 転送先へのメモリー引き継ぎに失敗しました: {}", e);
    }

    let _ = app_handle.emit(
        "repo-artifact-changed",
        serde_json::json!({
            "repositoryId": repository_id,
            "artifactId": artifact_id,
            "command": "create",
        }),
    );
    if let Some(pool) = app_handle.try_state::<report_db::ReportPool>() {
        // 日次サマリの artifact_added/removed は `artifact_change:create` /
        // `artifact_change:delete` を前方一致で数えるため、意味の異なるリポジトリ転送は
        // 別 kind にして既存カウンタを汚さない
        let _ = report_db::insert(&pool.0, "repo_artifact_change:copy", &artifact_id).await;
    }

    Ok(CopyArtifactResult {
        status: "copied".to_string(),
        repository_id,
        repository_name,
    })
}

/// アーティファクトビューアのスコープ表示名。
///
/// ビューア URL は ID しか載せない（リンクを書く側は遷移先の名前を知らないため）ので、
/// 名前はビューア起動後にこのコマンドで settings から解決する。
#[derive(serde::Serialize)]
struct ArtifactScopeInfo {
    /// ヘッダー・ウィンドウタイトルに出す名前（worktree スコープならワークツリー名、
    /// repository スコープならリポジトリ名）
    #[serde(rename = "displayName")]
    display_name: String,
    /// 「〜へ転送」ボタンのラベルに使う所属リポジトリ名。解決できなければ None
    #[serde(rename = "repositoryName")]
    repository_name: Option<String>,
}

/// ビューア URL に載っている scope + ID から表示名を解決する。
/// 見つからない場合はエラーにせず ID をそのまま表示名に使わせる（呼び出し側でフォールバック）。
#[tauri::command]
fn resolve_artifact_scope(
    settings_manager: State<SettingsManager>,
    scope: String,
    id: String,
) -> Result<ArtifactScopeInfo, String> {
    let settings = settings_manager.get();
    if scope == "repository" {
        let repo = settings
            .repositories
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| format!("リポジトリが見つかりません: {}", id))?;
        return Ok(ArtifactScopeInfo {
            display_name: repo.name.clone(),
            repository_name: Some(repo.name.clone()),
        });
    }
    let worktree = settings
        .worktrees
        .iter()
        .find(|w| w.id == id)
        .ok_or_else(|| format!("ワークツリーが見つかりません: {}", id))?;
    Ok(ArtifactScopeInfo {
        display_name: worktree.name.clone(),
        repository_name: Some(worktree.repository_name.clone()),
    })
}

#[tauri::command]
async fn delete_repo_artifact(
    app_handle: tauri::AppHandle,
    repository_id: String,
    artifact_id: String,
) -> Result<(), String> {
    validate_path_component(&artifact_id)?;
    let dir = repo_artifacts_dir(&app_handle, &repository_id)?;
    let artifact_path = dir.join(format!("{}.json", artifact_id));
    let state_path = artifact_state_path(&dir, &artifact_id);
    let deleted = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if !artifact_path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&artifact_path).map_err(|e| e.to_string())?;
        // サイドカーは無くても正常なので、消せなくても本体の削除は成功として扱う
        let _ = std::fs::remove_file(&state_path);
        Ok(true)
    })
    .await
    .map_err(|e| format!("task join error: {}", e))??;

    if deleted {
        let _ = app_handle.emit(
            "repo-artifact-changed",
            serde_json::json!({
                "repositoryId": repository_id,
                "artifactId": artifact_id,
                "command": "delete",
            }),
        );
        if let Some(pool) = app_handle.try_state::<report_db::ReportPool>() {
            // ワークツリー単位の削除を数える `artifact_change:delete` とは区別する
            let _ = report_db::insert(&pool.0, "repo_artifact_change:delete", &artifact_id).await;
        }
    }
    Ok(())
}

// ─── レポートコマンド ─────────────────────────────────────────────────────────

#[tauri::command]
async fn get_report_summary(
    app_handle: tauri::AppHandle,
    date: String,
    tz_offset_min: i64,
) -> Result<report_db::ReportSummary, String> {
    let pool = app_handle
        .try_state::<report_db::ReportPool>()
        .ok_or_else(|| "Report DB not initialized".to_string())?;
    report_db::summary_for_date(&pool.0, &date, tz_offset_min).await
}

// ─── タスク DB コマンド ───────────────────────────────────────────────────────

#[tauri::command]
async fn save_task(
    app_handle: tauri::AppHandle,
    task: task_db::TaskRow,
) -> Result<(), String> {
    let pool = app_handle
        .try_state::<task_db::TaskPool>()
        .ok_or_else(|| "Task DB not initialized".to_string())?;
    task_db::save(&pool.0, &task).await
}

#[tauri::command]
async fn list_tasks(
    app_handle: tauri::AppHandle,
    search: String,
    offset: i64,
    limit: i64,
) -> Result<task_db::TaskListResult, String> {
    let pool = app_handle
        .try_state::<task_db::TaskPool>()
        .ok_or_else(|| "Task DB not initialized".to_string())?;
    task_db::list(&pool.0, &search, offset, limit).await
}

#[tauri::command]
async fn delete_task(
    app_handle: tauri::AppHandle,
    id: String,
) -> Result<(), String> {
    let pool = app_handle
        .try_state::<task_db::TaskPool>()
        .ok_or_else(|| "Task DB not initialized".to_string())?;
    task_db::delete(&pool.0, &id).await
}

// ─── ファイルシステム ユーティリティ ─────────────────────────────────────────

#[tauri::command]
fn path_exists(path: String) -> bool {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::PathExists);
    std::path::Path::new(&path).exists()
}

// ─── アーカイブ DB コマンド ───────────────────────────────────────────────────

#[tauri::command]
async fn save_archive(
    app_handle: tauri::AppHandle,
    archive: archive_db::ArchiveRow,
) -> Result<(), String> {
    let pool = app_handle
        .try_state::<archive_db::ArchivePool>()
        .ok_or_else(|| "Archive DB not initialized".to_string())?;
    archive_db::save(&pool.0, &archive).await
}

/// イベントの target 照合に必要な、ワークツリーの所属情報を解決する（#126）。
///
/// 呼び出し元から渡された値を優先し、無ければ settings から引く。**closed 経路では
/// settings 側の実体が既に消えている**（`removeWorktree` が afterRemove より先に
/// settings を書き換える）ため、フロントが持っている値を渡してもらうのが本筋で、
/// settings 参照はそれが無い場合のフォールバック。
///
/// ワークグループは未設定なら先頭グループへフォールバックする（`resolve_workgroup` /
/// フロントの `resolvedGroupId` と同じ規則。購読側の `workgroup:<id>` 解決と一致させる）。
fn resolve_event_scope(
    app_handle: &tauri::AppHandle,
    worktree_id: &str,
    repository_name: Option<String>,
    workgroup_id: Option<String>,
) -> (Option<String>, Option<String>) {
    let settings = app_handle.state::<SettingsManager>().get();
    let entry = settings.worktrees.iter().find(|w| w.id == worktree_id);
    let repo = repository_name
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| entry.map(|w| w.repository_name.clone()));
    let group_hint = workgroup_id
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .or_else(|| entry.and_then(|w| w.workgroup_id.clone()));
    // リポジトリ擬似ワークツリーはフロントのヒントより `is_repository` を優先して予約グループへ
    // （配送側 / 返答許可側と同じ `event_scope_group_id` を通す）
    let group = mcp_server::event_scope_group_id(&settings, entry, group_hint.as_deref());
    (repo, group)
}

/// `worktree.closed` イベントを event_db へ発行する（issue #123）。
///
/// **fire-and-forget**。close フローは既に oneshot + timeout の複雑な経路
/// （`CloseWorktreeAckRegistry`、ack タイムアウト 45 秒）なので、DB 書き込みと照合で
/// クローズ処理をブロックしない。DB 未初期化・書き込み失敗はログのみで握りつぶす。
///
/// 呼び出し元は `git worktree remove` の成功確認後の経路だけ。フロントの
/// `useWorktreeRemove.ts` は失敗・キャンセル・多重実行では afterRemove に到達しないため、
/// `Cancelled` / `Busy` / `Failed` では構造的に発火しない。
fn fire_worktree_closed(
    app_handle: &tauri::AppHandle,
    id: String,
    name: String,
    branch_name: String,
    repository_name: Option<String>,
    workgroup_id: Option<String>,
    actor: &'static str,
) {
    let (repository_name, workgroup_id) =
        resolve_event_scope(app_handle, &id, repository_name, workgroup_id);
    // 発火元で音 / OS 通知を鳴らすための経路（#140）。受信側にはトーストを出さないので
    // `notify-worktree` ではなく専用イベントに載せる。event_db の初期化状態とは
    // 無関係に鳴らしてよいので、購読配送より前に出す。
    mcp_server::emit_worktree_event_fired(app_handle, &name, event_db::NotifyKind::WorktreeClosed);
    let handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let Some(pool) = handle.try_state::<event_db::EventPool>() else {
            log::debug!("[event] Event DB not initialized; skipping worktree.closed for {}", name);
            return;
        };
        let now = event_db::now_ms();
        let body = serde_json::json!({
            "worktreeId": id,
            "worktreeName": name,
            "branchName": branch_name,
        })
        .to_string();
        let event = event_db::EventRow {
            id: uuid::Uuid::new_v4().to_string(),
            source_worktree_id: id.clone(),
            // close 経路は terminal_id を運んでいない（クローズ実行者のタブは特定できない）。
            // 自己エコー抑止は subscriber_worktree_id == source_worktree_id 側で効く。
            source_terminal_id: None,
            kind: event_db::KIND_WORKTREE_CLOSED.to_string(),
            body,
            actor: Some(actor.to_string()),
            created_at: now,
            // ユーザー操作が起点なので連鎖の深さは 0。配送がイベントを生む経路は
            // 現状存在しないが、#126 の自由文メッセージで往復が起きたときに
            // `MAX_EVENT_DEPTH` で止められるよう最初から持たせておく（#125 §3）。
            depth: 0,
            origin: Some(format!("worktree-remove:{}", actor)),
        };
        if let Err(e) = event_db::insert_event(&pool.0, &event).await {
            log::warn!("[event] failed to record worktree.closed for {}: {}", name, e);
            return;
        }
        let targets = event_db::matching_targets(
            &id,
            workgroup_id.as_deref(),
            repository_name.as_deref(),
        );
        match event_db::fanout(&pool.0, &event, &targets, now).await {
            Ok(count) => {
                log::info!(
                    "[event] worktree.closed worktree={} actor={} targets={:?} delivered={}",
                    name,
                    actor,
                    targets,
                    count
                );
                if count > 0 {
                    // 待機中の宛先への押し込み / spawn は配送ワーカーが直列に処理する。
                    event_delivery::notify_event_queued(&handle);
                }
            }
            Err(e) => log::warn!("[event] fanout failed for {}: {}", name, e),
        }
        // このワークツリーを購読していた行はもう二度とマッチしない（ID は再利用されない）。
        // 配送を終えた後に消して `list_subscriptions` に死んだ行を残さない。
        match event_db::delete_subscriptions_for_target(&pool.0, &id).await {
            Ok(n) if n > 0 => log::info!(
                "[event] removed {} subscription(s) targeting closed worktree={}",
                n,
                name
            ),
            Ok(_) => {}
            Err(e) => log::warn!("[event] delete_subscriptions_for_target failed for {}: {}", name, e),
        }
        // 購読者側がこのワークツリーだった場合のゴミ掃除。fanout の後に行う
        // （自己エコー抑止があるため相互に干渉しない）。
        match event_db::purge_subscriber_worktree(&pool.0, &id).await {
            Ok((subs, inbox)) if subs > 0 || inbox > 0 => log::info!(
                "[event] purged subscriber rows for closed worktree={} subscriptions={} inbox={}",
                name,
                subs,
                inbox
            ),
            Ok(_) => {}
            Err(e) => log::warn!("[event] purge_subscriber_worktree failed for {}: {}", name, e),
        }
        if let Err(e) =
            event_db::purge_expired(&pool.0, now, event_db::INBOX_RETENTION_MS).await
        {
            log::warn!("[event] purge_expired failed: {}", e);
        }
        // 上の3つで購読行が消えているので、カードの購読バッジ（#137）へ知らせる。
        // ここが無いと、A をクローズしても A を購読していた B のカードが ↓1 を出し
        // 続ける。`fanout` の `count == 0`（誰も購読していない）ときは
        // `notify_event_queued` も走らないので、配送ワーカー側の emit には頼れない。
        // count > 0 でも購読の削除は fanout の後なので、ワーカーの emit がこの削除を
        // 反映している保証がない。
        let _ = handle.emit("event-inbox-changed", ());
    });
}

/// `worktree.created` イベントを event_db へ発行する（issue #126）。
///
/// `fire_worktree_closed` と対称で fire-and-forget。発火点は `notify_worktree_added`
/// —— 手動作成（`App.vue`）とタスク実行（`useTaskExecution.ts`）の**両経路が必ず通る
/// 唯一の Tauri コマンド**で、`notify_worktree_archived` と同じチョークポイント原則に従う。
///
/// #126 本文は `mcp_server.rs` の `worktree-added` リスナー（`broadcast_worktree_added` と
/// 同じ場所）を提案しているが、そのリスナーは `start_mcp_server` でしか登録されず、
/// MCP サーバが停止中 / 再起動中には発火しない穴が残るため、こちらを選んだ。
fn fire_worktree_created(
    app_handle: &tauri::AppHandle,
    id: String,
    name: String,
    branch_name: String,
    repository_name: Option<String>,
    workgroup_id: Option<String>,
) {
    let (repository_name, workgroup_id) =
        resolve_event_scope(app_handle, &id, repository_name, workgroup_id);
    // 発火元で音 / OS 通知を鳴らす（#140）。`worktree.closed` と同じ理由で専用イベント。
    mcp_server::emit_worktree_event_fired(app_handle, &name, event_db::NotifyKind::WorktreeCreated);
    let handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let Some(pool) = handle.try_state::<event_db::EventPool>() else {
            log::debug!("[event] Event DB not initialized; skipping worktree.created for {}", name);
            return;
        };
        // `created` はワークツリーごとに一度きりの意味を持つが、`useTaskExecution.ts` は
        // セットアップ成功時と失敗時の両分岐から `notify_worktree_added` を呼ぶ形なので、
        // 経路次第で二度叩かれうる。二重に積むと購読者が同じ作成を2回読むことになる。
        match event_db::has_event(&pool.0, &id, event_db::KIND_WORKTREE_CREATED).await {
            Ok(true) => {
                log::debug!("[event] worktree.created は既に発行済み worktree={}", name);
                return;
            }
            Ok(false) => {}
            Err(e) => log::warn!("[event] has_event failed for {}: {}", name, e),
        }
        let now = event_db::now_ms();
        let body = serde_json::json!({
            "worktreeId": id,
            "worktreeName": name,
            "branchName": branch_name,
            "repositoryName": repository_name,
            "workgroupId": workgroup_id,
        })
        .to_string();
        let event = event_db::EventRow {
            // **決定的な id にする。** 上の `has_event` は check-then-act なので、
            // 同時に2回呼ばれると両方が「未発行」を見て2件積みうる。id を固定すると
            // 2件目は `INSERT OR REPLACE` で同じ行を上書きし、`fanout` も
            // `UNIQUE(subscriber_terminal_id, event_id)` で弾かれるため構造的に1件になる。
            id: format!("{}:{}", event_db::KIND_WORKTREE_CREATED, id),
            source_worktree_id: id.clone(),
            // 作成経路も terminal_id を運んでいない（作成を実行したタブは特定できない）。
            source_terminal_id: None,
            kind: event_db::KIND_WORKTREE_CREATED.to_string(),
            body,
            actor: Some("worktree-add".to_string()),
            created_at: now,
            // ユーザー操作 / タスク実行が起点なので連鎖の深さは 0。
            depth: 0,
            origin: Some("worktree-add".to_string()),
        };
        if let Err(e) = event_db::insert_event(&pool.0, &event).await {
            log::warn!("[event] failed to record worktree.created for {}: {}", name, e);
            return;
        }
        let targets = event_db::matching_targets(
            &id,
            workgroup_id.as_deref(),
            repository_name.as_deref(),
        );
        match event_db::fanout(&pool.0, &event, &targets, now).await {
            Ok(count) => {
                log::info!(
                    "[event] worktree.created worktree={} targets={:?} delivered={}",
                    name,
                    targets,
                    count
                );
                if count > 0 {
                    event_delivery::notify_event_queued(&handle);
                }
            }
            Err(e) => log::warn!("[event] fanout failed for {}: {}", name, e),
        }
    });
}

/// ワークツリーのアーカイブ（削除）が完了した後にMCPクライアントへ通知する。
/// git worktree remove の成功確認後にフロントエンドから呼び出す。
///
/// `repository_name` / `workgroup_id` は `repo:` / `workgroup:` 購読の照合用（#126）。
/// この時点で settings 上の実体は既に消えているためフロントから渡してもらう（省略可）。
#[tauri::command]
fn notify_worktree_archived(
    app_handle: tauri::AppHandle,
    id: String,
    name: String,
    branch_name: String,
    repository_name: Option<String>,
    workgroup_id: Option<String>,
) {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::NotifyWorktreeArchived);
    let _ = app_handle.emit("worktree-archived", serde_json::json!({
        "id": id,
        "name": name,
        "branchName": branch_name,
    }));
    fire_worktree_closed(&app_handle, id, name, branch_name, repository_name, workgroup_id, "archive");
}

/// アーカイブせずにワークツリーを削除したときの `worktree.closed` 発行用。
/// `worktree-archived` の MCP ブロードキャストは行わない（アーカイブしていないため）が、
/// 購読者にとっては「作業が終わった」という同じ意味を持つのでイベントは発行する。
#[tauri::command]
fn notify_worktree_closed(
    app_handle: tauri::AppHandle,
    id: String,
    name: String,
    branch_name: String,
    repository_name: Option<String>,
    workgroup_id: Option<String>,
) {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::NotifyWorktreeClosed);
    fire_worktree_closed(&app_handle, id, name, branch_name, repository_name, workgroup_id, "delete");
}

/// ワークツリーの追加が完了した後にMCPクライアントへ通知する。
/// git worktree add の成功確認後にフロントエンドから呼び出す。
///
/// `worktree.created` の発火点でもある（#126）。MCP ピアへの broadcast は
/// `worktree-added` リスナー側が担当し、購読配送はこちらの経路で行う。
#[tauri::command]
fn notify_worktree_added(
    app_handle: tauri::AppHandle,
    id: String,
    name: String,
    branch_name: String,
    repository_name: Option<String>,
    workgroup_id: Option<String>,
) {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::NotifyWorktreeAdded);
    let _ = app_handle.emit("worktree-added", serde_json::json!({
        "id": id,
        "name": name,
        "branchName": branch_name,
    }));
    fire_worktree_created(&app_handle, id, name, branch_name, repository_name, workgroup_id);
}

#[tauri::command]
async fn list_archives(
    app_handle: tauri::AppHandle,
    search: String,
    offset: i64,
    limit: i64,
) -> Result<archive_db::ArchiveListResult, String> {
    let pool = app_handle
        .try_state::<archive_db::ArchivePool>()
        .ok_or_else(|| "Archive DB not initialized".to_string())?;
    archive_db::list(&pool.0, &search, offset, limit).await
}

#[tauri::command]
async fn delete_archive(
    app_handle: tauri::AppHandle,
    id: String,
) -> Result<(), String> {
    let pool = app_handle
        .try_state::<archive_db::ArchivePool>()
        .ok_or_else(|| "Archive DB not initialized".to_string())?;
    archive_db::delete(&pool.0, &id).await
}

// ─── FS ウォッチャーコマンド ──────────────────────────────────────────────────

#[tauri::command]
fn start_fs_watch(
    app_handle: tauri::AppHandle,
    state: State<FsWatcherManager>,
    worktree_id: String,
    worktree_path: String,
) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::StartFsWatch);
    state.start_watching(app_handle, worktree_id, worktree_path)
}

#[tauri::command]
fn stop_fs_watch(state: State<FsWatcherManager>, worktree_id: String) -> Result<(), String> {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::StopFsWatch);
    state.stop_watching(&worktree_id)
}

fn is_mcp_enabled() -> bool {
    std::env::var("MCP_SERVER_ENABLED")
        .map(|v| v != "false")
        .unwrap_or(true)
}

#[tauri::command]
fn set_debug_mode(enabled: bool) {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::SetDebugMode);
    if enabled {
        log::set_max_level(log::LevelFilter::Debug);
    } else {
        log::set_max_level(log::LevelFilter::Info);
    }
    log::info!("Debug mode changed to: {}", enabled);
}

#[tauri::command]
fn get_debug_mode() -> bool {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::GetDebugMode);
    log::max_level() >= log::LevelFilter::Debug
}

/// 動作確認用: 初回起動ウィザードを毎回表示するか (ORETACHI_FORCE_WIZARD)。
/// run() 冒頭で .env* 一式 (Vite 規約準拠、.env.development.local が最優先) を読むため、
/// dev では .env.development.local 等で true にすると毎回表示される。
/// インストール済みアプリでは .env* が存在しないため実質常に false になる。
#[tauri::command]
fn get_force_wizard() -> bool {
    let _bc = main_thread_watch::enter(main_thread_watch::Activity::GetForceWizard);
    std::env::var("ORETACHI_FORCE_WIZARD")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false)
}

/// 猫ターミナル向けシステムメトリクスのポーリングを開始する。
#[tauri::command]
fn system_metrics_start(app_handle: tauri::AppHandle, state: State<SystemMetricsState>) {
    state.start(app_handle);
}

/// システムメトリクスのポーリングを停止する。
#[tauri::command]
fn system_metrics_stop(state: State<SystemMetricsState>) {
    state.stop();
}

/// メインウィンドウの WebView2 にネイティブ診断イベントを登録する (Windows 限定)。
///
/// - `ProcessFailed`: browser/renderer/GPU 等のプロセス破綻を ERROR ログ (kind は名前付き)。
///   完全アイドル中のフリーズ (WebView2Feedback #4141: idle 時 browser プロセス破綻) を
///   **アプリ側ログに初めて残す** 決定打。
/// - `NewBrowserVersionAvailable`: WebView2 ランタイム自動更新検知を WARN ログ。更新→破綻仮説の裏付け/反証用。
///
/// 失敗してもアプリ動作には影響させない。基本は記録のみだが、**GPU プロセス終了 (kind=6) だけは
/// 例外として `webview-gpu-lost` イベントを全 webview へ emit する** (#444)。GPU 消失後は
/// xterm WebGL のテクスチャアトラスが空白のまま残り、端末が文字抜けで復旧しないため、
/// フロント側 (useTerminalVisibility) がアトラスを作り直せるようにする。
#[cfg(target_os = "windows")]
fn subscribe_webview2_diagnostics(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2ProcessFailedEventArgs, COREWEBVIEW2_PROCESS_FAILED_KIND,
    };
    use webview2_com::{NewBrowserVersionAvailableEventHandler, ProcessFailedEventHandler};

    /// COREWEBVIEW2_PROCESS_FAILED_KIND の値 (WebView2 SDK 定義)。
    const KIND_GPU_PROCESS_EXITED: i32 = 6;
    fn kind_name(kind: i32) -> &'static str {
        match kind {
            0 => "BROWSER_PROCESS_EXITED",
            1 => "RENDER_PROCESS_EXITED",
            2 => "RENDER_PROCESS_UNRESPONSIVE",
            3 => "FRAME_RENDER_PROCESS_EXITED",
            4 => "UTILITY_PROCESS_EXITED",
            5 => "SANDBOX_HELPER_PROCESS_EXITED",
            6 => "GPU_PROCESS_EXITED",
            7 => "PPAPI_PLUGIN_PROCESS_EXITED",
            8 => "PPAPI_BROKER_PROCESS_EXITED",
            9 => "UNKNOWN_PROCESS_EXITED",
            _ => "UNRECOGNIZED",
        }
    }

    let app_handle = window.app_handle().clone();
    let result = window.with_webview(move |webview| unsafe {
        // ProcessFailed は ICoreWebView2 直下のイベント。
        match webview.controller().CoreWebView2() {
            Ok(core) => {
                let handler = ProcessFailedEventHandler::create(Box::new(
                    move |_sender, args: Option<ICoreWebView2ProcessFailedEventArgs>| {
                        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND(-1);
                        if let Some(a) = args.as_ref() {
                            let _ = a.ProcessFailedKind(&mut kind);
                        }
                        log::error!(
                            "[webview2] ProcessFailed kind={} ({}) (プロセス破綻; アイドル時フリーズの疑い WebView2Feedback#4141)",
                            kind.0,
                            kind_name(kind.0)
                        );
                        if kind.0 == KIND_GPU_PROCESS_EXITED {
                            // GPU プロセスは全 webview で共有。復旧は各 webview のフロントが行う (#444)。
                            if let Err(e) = app_handle.emit("webview-gpu-lost", ()) {
                                log::warn!("[webview2] webview-gpu-lost emit 失敗: {}", e);
                            }
                        }
                        Ok(())
                    },
                ));
                let mut token: i64 = 0;
                if let Err(e) = core.add_ProcessFailed(&handler, &mut token) {
                    log::warn!("[webview2] add_ProcessFailed failed: {}", e);
                } else {
                    log::info!("[webview2] ProcessFailed ハンドラ登録完了");
                }
            }
            Err(e) => log::warn!("[webview2] CoreWebView2() 取得失敗: {}", e),
        }

        // NewBrowserVersionAvailable は ICoreWebView2Environment のイベント。
        let env = webview.environment();
        let handler = NewBrowserVersionAvailableEventHandler::create(Box::new(|_env, _args| {
            log::warn!(
                "[webview2] NewBrowserVersionAvailable: WebView2 ランタイム自動更新を検知 (更新後のアイドル破綻に注意 WebView2Feedback#4141)"
            );
            Ok(())
        }));
        let mut token: i64 = 0;
        if let Err(e) = env.add_NewBrowserVersionAvailable(&handler, &mut token) {
            log::warn!("[webview2] add_NewBrowserVersionAvailable failed: {}", e);
        }
    });
    if let Err(e) = result {
        log::warn!("[webview2] with_webview failed (診断イベント未登録): {}", e);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // reqwest は rustls-no-provider で使っている。暗号プロバイダは自分で入れる（updater が更新確認で
    // 遅れて入れるのを待つと、それまで HTTPS が失敗する）。すでに入っていれば Err なので無視する
    app_net::ensure_crypto_provider();
    // Windows: インストーラ起動由来の RedirectionGuard 緩和策 (Enforce=1) を検出したら
    // explorer.exe 経由でセルフリローンチする (Issue #70)。リローンチ時は exit(0) して戻らない。
    // この時点ではロガー未初期化のため、結果は setup() に持ち越して記録する。
    #[cfg(target_os = "windows")]
    let redirection_guard_outcome = redirection_guard::relaunch_if_guarded();

    // Windows: tauri-plugin-notification はパスが \target\release で終わる場合に
    // AUMID を設定しないため、PowerShell として通知が表示される問題を回避する。
    #[cfg(target_os = "windows")]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from("com.ia.oretachi"));
        }
    }

    // メインスレッド・ブレッドクラムの単調時計を初期化する (以降の enter() より前に必須)。
    main_thread_watch::init();

    // .env 読み込み（Vite の .env 規約に準拠: 優先度 .{mode}.local > .{mode} > .local > base）
    // builder チェーンより前に読み込む必要があるためここで実施。
    // 読み込み順は「低優先 → 高優先」で、後勝ち（override）になるよう並べる。
    // from_filename(_override) は cwd とその親を探索するため、cwd が src-tauri でも
    // リポジトリルートの .env* 一式を解決する。
    let _ = dotenvy::from_filename(".env"); // base（既存のシェル環境変数は上書きしない）
    let _ = dotenvy::from_filename_override(".env.local"); // 全モード共通のローカル上書き
    if cfg!(debug_assertions) {
        let _ = dotenvy::from_filename_override(".env.development");
        let _ = dotenvy::from_filename_override(".env.development.local");
    }

    // 継承した ORETACHI_TERMINAL_ID を自プロセスの env から除去する。
    // oretachi 自身を oretachi のターミナルタブから起動した場合（`pnpm run tauri dev` の
    // 開発フローなど）、親タブの terminal_id がアプリの env に残る。子プロセスの spawn は
    // すべて親 env を継承する（process_utils::make_command / make_async_command）ため、
    // そのままだと AI 判定やタスク生成でヘッドレス起動される claude とその hook が、
    // 無関係な別タブの terminal_id を自分の ID として報告してしまう。
    // PTY タブ自身は spawn 時に cmd.env で必ず上書きするので、ここで消して困る経路はない。
    std::env::remove_var("ORETACHI_TERMINAL_ID");

    // ORETACHI_DEBUG 環境変数でデバッグモードを判定（起動時点で確定）
    let env_debug = std::env::var("ORETACHI_DEBUG")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    #[cfg(target_os = "windows")]
    let (acrylic_enabled, acrylic_opacity, acrylic_color) = acrylic::load_settings();
    #[cfg(not(target_os = "windows"))]
    let acrylic_enabled = true;

    // MCP の有効/無効をプロセス起動時に一度だけ評価し、セットアップと終了ハンドラで共有する。
    // 実行中に環境変数が変更された場合でも起動時の判断と終了時の判断が一致する。
    let mcp_enabled = is_mcp_enabled();

    let mut builder = tauri::Builder::default();

    // 多重起動防止 (重複起動すると同一ログ/settings/SQLite への並行書き込みと
    // ワークツリー復元による PTY/AI エージェントの重複 spawn が起きる)。
    // single-instance プラグインは「最初に登録する」ことが公式要件。
    // dev と本番は識別子 com.ia.oretachi を共有するため、debug ビルドでは登録しない
    // (本番稼働中に `pnpm run tauri dev` が起動できなくなるのを避ける)。
    #[cfg(not(debug_assertions))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            log::warn!("[single-instance] 二重起動を検出。既存インスタンスの main ウィンドウを前面化する");
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show(); // トレイ常駐で非表示のケースに対応
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }));
    }

    if acrylic_enabled {
        builder = builder.plugin(tauri_plugin_liquid_glass::init());

        #[cfg(target_os = "windows")]
        {
            let (r, g, b) = acrylic::parse_color(&acrylic_color);
            let a = acrylic_opacity;
            builder = builder.plugin(
                tauri::plugin::Builder::<tauri::Wry>::new("acrylic-effect")
                    .on_window_ready(move |window| {
                        let _bc = main_thread_watch::enter(main_thread_watch::Activity::WindowReady);
                        // アプリのウィンドウ（appinst-*）は対象外（透明なサブウィンドウがぼかしになるため）
                        if window.label().starts_with(app_instance::LABEL_PREFIX) {
                            return;
                        }
                        if let Ok(hwnd) = window.hwnd() {
                            acrylic::setup(hwnd.0, r, g, b, a);
                        }
                        let _ = window;
                    })
                    .build(),
            );
        }
    }
    let mut builder = builder
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    Target::new(TargetKind::LogDir { file_name: None }),
                    Target::new(TargetKind::Stdout),
                ])
                .rotation_strategy(RotationStrategy::KeepAll)
                .max_file_size(100_000_000) // 100MB
                .timezone_strategy(TimezoneStrategy::UseLocal)
                .level(log::LevelFilter::Debug)
                .build(),
        )
        .plugin(
            tauri_plugin_window_state::Builder::new()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        .difference(tauri_plugin_window_state::StateFlags::DECORATIONS),
                )
                .with_denylist(&["tray-popup"])
                // アプリの常駐ウィンドウ（appinst-N）は追跡しない。ラベルは起動のたびに採番し直すので、
                // 保存された位置・可視状態が別のアプリへ引き継がれて勝手に表示されうる。
                // 再起動をまたいで復活しないものなので、保存する意味も無い
                .with_filter(|label| !label.starts_with(app_instance::LABEL_PREFIX))
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(
            tauri_plugin_prevent_default::Builder::new()
                .with_flags(tauri_plugin_prevent_default::Flags::CONTEXT_MENU)
                .build(),
        );

    #[cfg(debug_assertions)]
    {
        // 別ワークツリーで dev ビルドを同時に立ち上げると 4000 の bind に失敗して
        // 起動そのものが panic するため、env で退避できるようにしておく。
        let tauri_mcp_port = mcp_server::env_port_override("ORETACHI_TAURI_MCP_PORT", 4000);
        builder = builder.plugin(tauri_plugin_mcp::init_with_config(
            tauri_plugin_mcp::PluginConfig::new("oretachi".to_string())
                .tcp_localhost(tauri_mcp_port),
        ));
    }

    let app = builder
        .register_asynchronous_uri_scheme_protocol("appmedia", app_media::handle)
        .manage(PtyManager::new())
        .manage(WorktreeRemoveManager::new())
        .manage(SettingsManager::new())
        .manage(mcp_server::McpServerManager::new())
        .manage(mcp_server::McpPeerRegistry(std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()))))
        .manage(mcp_server::DetachedWorktreeRegistry::default())
        .manage(artifact_lock::ArtifactOpenRegistry::new())
        .manage(app_grant::AppGrantStore::new())
        .manage(app_instance::AppInstanceRegistry::default())
        .manage(ai_terminal::AiTerminalRegistry::default())
        .manage(ai_terminal::SpawnWaiters::default())
        .manage(app_db::AppDbRegistry::default())
        .manage(app_net::AppNetRegistry::default())
        .manage(app_media::AppMediaRegistry::default())
        .manage(app_ws::AppWsRegistry::default())
        .manage(app_subwindow::AppSubWindowRegistry::default())
        .manage(app_audio::AppAudioRegistry::default())
        .manage(app_scheduler::AppSchedulerRegistry::default())
        .manage(mcp_server::NotificationRegistry::default())
        .manage(mcp_server::CloseWorktreeAckRegistry::default())
        .manage(mcp_server::ImportWorktreeAckRegistry::default())
        .manage(mcp_server::DebugSnapshotAckRegistry::default())
        .manage(ai_judge::ApprovalManager::new())
        .manage(ai_commit_message::CommitMessageManager::new())
        .manage(ai_description::DescriptionManager::new())
        .manage(task_executor::TaskGenerateManager::new())
        .manage(FsWatcherManager::new())
        .manage(SystemMetricsState::new())
        .manage(PendingUpdate::default())
        // ReportPool は setup() 内で非同期初期化するため、ここでは登録しない
        .invoke_handler(tauri::generate_handler![
            set_taskbar_badge,
            pty_spawn,
            pty_write,
            pty_write_locked,
            pty_resize,
            pty_kill,
            pty_set_ai_agent,
            pty_is_ai_agent,
            get_settings,
            save_settings,
            git_validate_repo,
            git_repo_root,
            git_pull,
            git_worktree_add,
            git_worktree_remove,
            cancel_worktree_remove,
            git_worktree_restore,
            git_worktree_current_branch,
            git_list_branches,
            detect_package_manager,
            read_gitignore,
            detect_tsbuildinfo_files,
            copy_gitignore_targets,
            write_claude_plugin_config,
            setup_home_claude_dir,
            get_default_home_agent_prompt,
            copy_claude_session_data,
            copy_working_changes,
            git_merge_branch,
            git_delete_branch,
            git_list_files,
            list_dir_entries,
            git_read_file,
            git_get_merge_message,
            git_get_status,
            git_get_file_diff,
            git_get_commit_files,
            git_get_commit_file_diff,
            git_get_log,
            git_stage_all,
            git_commit,
            detect_ides,
            detect_ai_agents,
            open_in_ide,
            open_in_file_explorer,
            open_log_dir,
            get_mcp_status,
            get_artifact_web_viewer_url,
            restart_mcp_server,
            regenerate_mcp_api_key,
            mcp_server::register_detached_worktree,
            mcp_server::unregister_detached_worktree,
            mcp_server::sync_notification_state,
            mcp_server::mcp_close_worktree_result,
            mcp_server::mcp_import_worktree_result,
            mcp_server::mcp_debug_terminal_snapshot_result,
            download_update,
            install_downloaded_update,
            ai_judge::judge_approval,
            ai_judge::cancel_approval,
            ai_commit_message::generate_commit_message,
            ai_commit_message::cancel_commit_message_generation,
            ai_description::generate_description_from_plan,
            ai_description::cancel_description_generation,
            terminal_session::save_terminal_session,
            terminal_session::load_terminal_session,
            terminal_session::delete_terminal_session,
            task_executor::task_generate,
            task_executor::cancel_task_generate,
            task_executor::write_temp_prompt,
            task_executor::list_claude_agents,
            list_artifacts,
            read_artifact,
            delete_artifacts,
            delete_artifact,
            list_artifact_states,
            set_artifact_pinned,
            artifact_comments::add_artifact_comment,
            artifact_comments::reply_artifact_comment,
            artifact_comments::set_artifact_comment_resolved,
            artifact_comments::resolve_all_artifact_comments,
            artifact_comments::delete_artifact_comment,
            set_artifact_memory,
            list_repo_artifacts,
            read_repo_artifact,
            copy_artifact_to_repository,
            artifact_export::export_artifact,
            artifact_export::import_artifact,
            delete_repo_artifact,
            resolve_artifact_scope,
            artifact_lock_heartbeat_interval,
            artifact_lock_touch,
            artifact_lock_release,
            artifact_call_mcp_tool,
            app_instance::app_instance_start,
            app_instance::app_instance_stop,
            app_instance::app_instance_toggle_visible,
            app_instance::app_instance_status,
            app_instance::app_instance_log,
            app_instance::app_instance_grant,
            app_instance::app_instance_bootstrap,
            app_instance::app_instance_report,
            app_instance::app_open_external_url,
            app_instance::app_call_mcp_tool,
            ai_terminal::app_ai_terminal_open,
            ai_terminal::app_ai_terminal_write,
            ai_terminal::app_ai_terminal_send_keys,
            ai_terminal::app_ai_terminal_read,
            ai_terminal::app_ai_terminal_inspect_prompt,
            ai_terminal::app_ai_terminal_answer_prompt,
            ai_terminal::app_ai_terminal_close,
            ai_terminal::app_ai_terminal_list,
            ai_terminal::ai_terminal_spawn_result,
            ai_terminal::list_owned_ai_terminals,
            app_fs::app_fs_read,
            app_fs::app_fs_write,
            app_fs::app_fs_list,
            app_fs::app_fs_remove,
            app_db::app_db_query,
            app_db::app_db_execute,
            app_db::app_db_close,
            app_net::app_net_fetch,
            app_ws::app_ws_open,
            app_ws::app_ws_send,
            app_ws::app_ws_close,
            app_ws::app_ws_close_all,
            app_audio::app_audio_start,
            app_audio::app_audio_stop,
            app_audio::app_audio_stop_for_instance,
            app_subwindow::app_subwindow_open,
            app_subwindow::app_subwindow_close,
            app_subwindow::app_subwindow_list,
            app_subwindow::app_subwindow_set_position,
            app_subwindow::app_subwindow_set_size,
            app_subwindow::app_subwindow_set_attributes,
            app_subwindow::app_subwindow_start_drag,
            app_instance::app_set_memory,
            app_instance::app_get_memory,
            artifact_comments::app_comment_mode_set,
            artifact_comments::app_comment_mode_get,
            artifact_comments::app_comment_mode_exit,
            artifact_comments::app_comments_list,
            artifact_comments::app_comment_add,
            artifact_comments::app_comment_reply,
            artifact_comments::app_comment_resolve,
            artifact_comments::app_comment_remove,
            app_instance::app_grant_respond,
            app_instance::list_pending_app_grants,
            app_instance::list_app_instances,
            app_instance::revoke_app_grant,
            start_fs_watch,
            stop_fs_watch,
            settings::list_system_sounds,
            settings::copy_custom_sound,
            settings::read_audio_file,
            apply_acrylic_effect,
            get_report_summary,
            save_task,
            list_tasks,
            delete_task,
            path_exists,
            save_archive,
            notify_worktree_archived,
            notify_worktree_closed,
            notify_worktree_added,
            list_archives,
            delete_archive,
            event_delivery::event_list_subscriptions,
            event_delivery::event_list_orphaned_groups,
            event_delivery::event_rebind_group,
            event_delivery::event_unsubscribe,
            event_delivery::event_forget_target,
            event_delivery::event_ack_all,
            event_delivery::event_terminal_unread,
            event_delivery::event_spawn_result,
            event_delivery::resolve_auto_approval_hold,
            set_debug_mode,
            get_debug_mode,
            get_force_wizard,
            system_metrics_start,
            system_metrics_stop,
        ])
        .setup(move |app| {
            // env var が false の場合は DB初期化などの起動ログを含め debug! を抑制する。
            // settings.debug_mode は後で読み込まれるため、env var のみで先行設定する。
            if !env_debug {
                log::set_max_level(log::LevelFilter::Info);
            }

            // 子プロセス（WebView2 等）を Job Object に取り込み、親終了時に OS レベルで
            // 巻き込み終了させる。MCP サーバ spawn や window.show() より前に割り当てて
            // 以降生成される全子プロセスを確実に Job 配下に入れる。
            job_object::assign_current_process_to_job();

            // 起動中のアプリへのコード更新の反映（権限が変われば再承認、変わらなければリロード）
            app_instance::install_listeners(app.handle());

            #[cfg(target_os = "windows")]
            match &redirection_guard_outcome {
                redirection_guard::GuardOutcome::NotGuarded => {}
                redirection_guard::GuardOutcome::RelaunchedPreviously => {
                    log::info!(
                        "[RedirectionGuard] 緩和策 (Enforce=1) を検出したため explorer.exe 経由で再起動した"
                    );
                }
                redirection_guard::GuardOutcome::StillGuarded => {
                    log::warn!(
                        "[RedirectionGuard] リローンチ後も緩和策 (Enforce=1) が残っている。ターミナル内のジャンクション操作 (pnpm install 等) が失敗する可能性がある"
                    );
                }
                redirection_guard::GuardOutcome::RelaunchSkipped(reason) => {
                    log::warn!(
                        "[RedirectionGuard] 緩和策 (Enforce=1) を検出したが起動を継続: {reason}。ターミナル内のジャンクション操作 (pnpm install 等) が失敗する可能性がある"
                    );
                }
            }

            // レポート DB を同期的に初期化（ファイル接続のみで高速、起動前に完了させる）
            {
                let handle = app.handle().clone();
                tauri::async_runtime::block_on(async move {
                    match report_db::init_report_db(&handle).await {
                        Ok(pool) => {
                            handle.manage(report_db::ReportPool(pool));
                            log::debug!("[ReportDB] Initialized successfully");
                        }
                        Err(e) => {
                            log::warn!("[ReportDB] Failed to initialize: {}", e);
                        }
                    }
                });
            }

            // タスク DB を同期的に初期化
            {
                let handle = app.handle().clone();
                tauri::async_runtime::block_on(async move {
                    match task_db::init_task_db(&handle).await {
                        Ok(pool) => {
                            handle.manage(task_db::TaskPool(pool));
                            log::debug!("[TaskDB] Initialized successfully");
                        }
                        Err(e) => {
                            log::warn!("[TaskDB] Failed to initialize: {}", e);
                        }
                    }
                });
            }

            // アーカイブ DB を同期的に初期化
            {
                let handle = app.handle().clone();
                tauri::async_runtime::block_on(async move {
                    match archive_db::init_archive_db(&handle).await {
                        Ok(pool) => {
                            handle.manage(archive_db::ArchivePool(pool));
                            log::debug!("[ArchiveDB] Initialized successfully");
                        }
                        Err(e) => {
                            log::warn!("[ArchiveDB] Failed to initialize: {}", e);
                        }
                    }
                });
            }

            // イベント / 購読 / inbox DB を同期的に初期化（issue #123）。
            // 失敗しても起動は続行する（購読機能だけが無効になる）。
            {
                let handle = app.handle().clone();
                tauri::async_runtime::block_on(async move {
                    match event_db::init_event_db(&handle).await {
                        Ok(pool) => {
                            let now = event_db::now_ms();
                            // `terminal_id` は PTY spawn ごとに発番され永続化されないため、
                            // 起動直後は前回の購読がどのタブからも到達できない。ただし
                            // **削除はしない**（#125）。数時間〜数日待って別ワークツリーの
                            // クローズを検知する、という #120 の動機②が再起動を挟んだ瞬間に
                            // 壊れるため。`orphaned` として保持し、同じワークツリーで次に
                            // AI タブが立った時点で引き継ぐ。
                            // 起動時は生存セッションが 0 件なので前回分がすべて対象になる。
                            match event_db::mark_orphaned_subscribers(&pool, &[], now).await {
                                Ok((subs, inbox, deleted)) if subs > 0 || inbox > 0 || deleted > 0 => log::info!(
                                    "[EventDB] 前回起動分を引き継ぎ待ちにした subscriptions={} inbox={} (逆引き不能で削除={}) — 同じワークツリーで AI タブが立てば引き継ぐ",
                                    subs, inbox, deleted
                                ),
                                Ok(_) => {}
                                Err(e) => {
                                    log::warn!("[EventDB] mark_orphaned_subscribers failed: {}", e)
                                }
                            }
                            // 引き継がれないまま保持期限を過ぎた分を掃除する（単調増加の防止）
                            match event_db::purge_orphaned_expired(
                                &pool,
                                now,
                                event_db::ORPHANED_RETENTION_MS,
                            )
                            .await
                            {
                                Ok((subs, inbox)) if subs > 0 || inbox > 0 => log::info!(
                                    "[EventDB] purged stale orphaned subscriptions={} inbox={}",
                                    subs, inbox
                                ),
                                Ok(_) => {}
                                Err(e) => log::warn!("[EventDB] purge_orphaned_expired failed: {}", e),
                            }
                            // 保持期限切れの inbox / 参照されない events をここで掃除する
                            match event_db::purge_expired(
                                &pool,
                                now,
                                event_db::INBOX_RETENTION_MS,
                            )
                            .await
                            {
                                Ok((subs, inbox, events)) if subs > 0 || inbox > 0 || events > 0 => {
                                    log::info!(
                                        "[EventDB] purged expired subscriptions={} inbox={} events={}",
                                        subs, inbox, events
                                    );
                                }
                                Ok(_) => {}
                                Err(e) => log::warn!("[EventDB] purge_expired failed: {}", e),
                            }
                            // 購読 kind のメモリインデックス（#140）。誰も購読していない
                            // 種別の発火で events.db を触らないための索引で、`EventPool` と
                            // **同じアーム**で manage する。DB 初期化に失敗すれば索引も
                            // 登録されず、全経路が「索引なし＝毎回 DB へ」に倒れる。
                            let subscribed_kinds = event_db::SubscribedKinds::new();
                            if let Err(e) =
                                event_db::rebuild_subscribed_kinds(&pool, &subscribed_kinds, now).await
                            {
                                // 構築できなくても未構築のまま進めてよい（毎回 DB へ行くだけ）。
                                log::warn!("[EventDB] 購読 kind インデックスの構築に失敗: {}", e);
                            }
                            handle.manage(subscribed_kinds);
                            // 配送ワーカー。`EventPool` と同じアームで manage するので、
                            // DB 初期化に失敗すればハンドルも登録されず全経路が no-op になる。
                            handle.manage(event_delivery::start(handle.clone(), pool.clone()));
                            handle.manage(event_db::EventPool(pool));
                            log::debug!("[EventDB] Initialized successfully");
                        }
                        Err(e) => {
                            log::warn!("[EventDB] Failed to initialize: {}", e);
                        }
                    }
                });
            }

            // アップデート後の再起動でPATHが不完全になる問題を修正:
            // NSISインストーラー経由で再起動した場合、ユーザーの完全なPATHが
            // 継承されないため、レジストリから最新PATHを取得して上書きする。
            #[cfg(target_os = "windows")]
            match crate::process_utils::refresh_path_from_registry() {
                Ok(path) => {
                    std::env::set_var("PATH", &path);
                    log::debug!("PATH refreshed from registry");
                }
                Err(e) => {
                    log::warn!("Failed to refresh PATH from registry: {}", e);
                }
            }

            #[cfg(target_os = "macos")]
            match crate::process_utils::refresh_path_from_login_shell() {
                Ok(path) => {
                    std::env::set_var("PATH", &path);
                    log::debug!("PATH refreshed from login shell");
                }
                Err(e) => {
                    log::warn!("Failed to refresh PATH from login shell: {}", e);
                }
            }

            if let Ok(log_dir) = app.path().app_log_dir() {
                log::info!("Application log directory: {:?}", log_dir);
            }
            let settings_manager = app.state::<SettingsManager>();
            settings_manager.init(app.handle());
            // アプリ形式アーティファクトの承認（host 側のファイル。壊れていれば承認なし = 再承認）
            match app.path().app_data_dir() {
                Ok(dir) => app.state::<app_grant::AppGrantStore>().init(&dir),
                Err(e) => log::warn!("[app-grant] app_data_dir を取得できません: {}", e),
            }

            // settings.debug_mode を反映: env=false かつ settings=true の場合は Debug に昇格
            {
                let settings_debug = settings_manager.get().debug_mode;
                let debug_enabled = env_debug || settings_debug;
                if debug_enabled && !env_debug {
                    // env_debug=false で既に Info に設定済みのため、settings で有効なら Debug に昇格
                    log::set_max_level(log::LevelFilter::Debug);
                } else if !debug_enabled {
                    // env_debug=true の場合は plugin が Debug にしているためここに来ない想定だが念のため
                    log::set_max_level(log::LevelFilter::Info);
                }
                log::info!(
                    "Debug mode: {} (env={}, settings={})",
                    debug_enabled, env_debug, settings_debug
                );
            }

            // Claude Code プラグインファイルを生成・更新（ORETACHI_PLUGIN_OVERWRITE=false で抑止）
            if claude_plugin::overwrite_enabled() {
                if let Err(e) = claude_plugin::generate_plugin_files(app.handle()) {
                    log::warn!("[ClaudePlugin] Failed to generate plugin files: {}", e);
                }
            } else {
                log::info!(
                    "[ClaudePlugin] ORETACHI_PLUGIN_OVERWRITE=false: プラグイン生成をスキップ"
                );
            }

            // AIエージェントインジケーター用ポーリング起動
            let pty_manager = app.state::<PtyManager>();
            pty_manager.start_polling(app.handle().clone());
            // PTY 出力 emit を 16ms 周期でコアレッシング（WebView2 IPC 飽和によるハング対策）
            pty_manager.start_output_flush(app.handle().clone());
            // WebView2 子プロセス(browser/renderer/gpu)の CPU を 30 秒ごとに記録（ハング前兆の追跡用）
            webview_proc_stats::start();

            // Webview ハング診断: heartbeat ループ（30秒間隔で ping → pong のラウンドトリップ計測）
            {
                use std::sync::Arc;
                // NOTE: ハング自動復旧（reload / WebView 再作成）を一時無効化したため、
                // AtomicBool（recreate_attempted 用）は未使用となり import から除外している。
                use std::sync::atomic::{AtomicU64, Ordering};
                use std::time::{Duration, SystemTime, UNIX_EPOCH};

                let last_pong_ms = Arc::new(AtomicU64::new(0));
                let last_pong_for_listener = last_pong_ms.clone();
                let heartbeat_handle = app.handle().clone();

                // pong リスナー登録
                heartbeat_handle.listen("__webview-heartbeat-pong", move |event: tauri::Event| {
                    #[derive(serde::Deserialize)]
                    struct PongPayload {
                        ts: u64,
                        mem: Option<u64>,
                        #[serde(rename = "blockedMs")]
                        blocked_ms: Option<u64>,
                        terminals: Option<TerminalStats>,
                    }
                    #[derive(serde::Deserialize)]
                    struct TerminalStats {
                        active: u32,
                        #[serde(rename = "totalMounts")]
                        total_mounts: u32,
                        #[serde(rename = "totalUnmounts")]
                        total_unmounts: u32,
                    }
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    last_pong_for_listener.store(now_ms, Ordering::Relaxed);
                    if let Ok(payload) = serde_json::from_str::<PongPayload>(event.payload()) {
                        let rtt = now_ms.saturating_sub(payload.ts);
                        let mem_mb = payload.mem.unwrap_or(0) / 1024 / 1024;
                        let blocked_ms = payload.blocked_ms.unwrap_or(0);
                        let ai_in_flight = crate::ai_judge::ai_in_flight();
                        if let Some(t) = &payload.terminals {
                            log::debug!(
                                "[heartbeat] pong rtt={}ms mem={}MB blockedMs={} aiInFlight={} terminals(active={} mounts={} unmounts={})",
                                rtt, mem_mb, blocked_ms, ai_in_flight, t.active, t.total_mounts, t.total_unmounts
                            );
                        } else {
                            log::debug!(
                                "[heartbeat] pong rtt={}ms mem={}MB blockedMs={} aiInFlight={}",
                                rtt, mem_mb, blocked_ms, ai_in_flight
                            );
                        }
                        if rtt > 5000 {
                            log::warn!("[heartbeat] webview response slow: rtt={}ms", rtt);
                        }
                        if blocked_ms >= 5000 {
                            log::warn!(
                                "[heartbeat] main thread blocked since last pong: {}ms",
                                blocked_ms
                            );
                        }
                    }
                });

                // ping ループ
                let ping_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut ping_pending_since: Option<u64> = None;
                    let mut unresponsive_logged_until_secs: u64 = 0;
                    // [一時無効化] 自動復旧（reload / WebView 再作成）がハング回復に失敗して
                    // アプリ全体をクラッシュさせるため、復旧アクションを無効化している。
                    // それに伴い以下の状態変数も未使用となるためコメントアウト:
                    //   - reload_attempted    : reload() を試行したか
                    //   - recreate_attempted  : WebView 再作成を試行したか
                    //   - recreate_generation : 再作成バックオフタスクの世代カウンタ
                    // let mut reload_attempted = false;
                    // let recreate_attempted = Arc::new(AtomicBool::new(false));
                    // let recreate_generation = Arc::new(AtomicU64::new(0));
                    loop {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        // pong が届いていれば pending をクリア（エラー判定より先に行う）
                        let last_pong = last_pong_ms.load(Ordering::Relaxed);
                        if last_pong > 0 && now_ms.saturating_sub(last_pong) < 35_000 {
                            ping_pending_since = None;
                            unresponsive_logged_until_secs = 0;
                            // [一時無効化] 復旧アクション無効化に伴い、復旧フラグの reset も不要。
                            // reload_attempted = false;
                            // recreate_attempted.store(false, Ordering::Relaxed);
                            // recreate_generation.fetch_add(1, Ordering::Relaxed);
                        }
                        // クリアされずに残っている場合のみ本当の未応答と判定
                        if let Some(pending_since) = ping_pending_since {
                            let unresponsive_secs = now_ms.saturating_sub(pending_since) / 1000;
                            // 90秒までは毎回、180秒で 1 回中間サイン、300秒で 1 回最終警告
                            // （無限連続出力を抑制しつつ、長時間フリーズ継続中かどうかの目安を残す）
                            let should_log = if unresponsive_secs <= 90 {
                                true
                            } else if unresponsive_secs >= 180
                                && unresponsive_logged_until_secs < 180
                            {
                                true
                            } else {
                                unresponsive_secs >= 300 && unresponsive_logged_until_secs < 300
                            };
                            if should_log {
                                log::error!(
                                    "[heartbeat] webview unresponsive, no pong for {}s aiInFlight={}",
                                    unresponsive_secs,
                                    crate::ai_judge::ai_in_flight()
                                );
                                if unresponsive_secs >= 300 {
                                    unresponsive_logged_until_secs = 300;
                                } else if unresponsive_secs >= 180 {
                                    unresponsive_logged_until_secs = 180;
                                }
                            }
                            // [一時無効化] 第1段階（30s 未応答）の WebView 強制リロード。
                            // 自動復旧がハング回復に失敗してアプリをクラッシュさせるため無効化。
                            // 診断ログ（上の未応答 ERROR ログ）は残し、復旧アクションのみ止める。
                            /*
                            // 第1段階（30s 未応答）: メインウィンドウの強制リロードを試みる。
                            // eval("location.reload()") は JS タスクキュー経由のため、JS メインスレッド
                            // が詰まっていると実行されない。WebviewWindow::reload() は Tauri runtime
                            // 経由で UI スレッドに post され、wry から ICoreWebView2::Reload() をネイ
                            // ティブ呼び出しするため、JS がブロック状態でも復帰できる場合がある。
                            if !reload_attempted && unresponsive_secs < 35 {
                                reload_attempted = true;
                                log::warn!("[heartbeat] attempting webview reload to recover from hang");
                                for (label, webview) in ping_handle.webview_windows() {
                                    if label == "main" {
                                        if let Err(e) = webview.reload() {
                                            log::error!("[heartbeat] reload failed for {}: {}", label, e);
                                        } else {
                                            log::info!("[heartbeat] reload triggered for {}", label);
                                        }
                                    }
                                }
                            }
                            */

                            // [一時無効化] 第2段階（95s 未応答）の WebView ウィンドウ destroy → 再作成。
                            // この復旧アクション（特に destroy → rebuild）がハング回復に失敗して
                            // アプリ全体をクラッシュさせる原因となっているため無効化する。
                            // 診断ログは残し、復旧アクションのみ止める。
                            /*
                            // 第2段階（95s 未応答）: reload が効かなかった場合は WebView ウィンドウ
                            // 自体を destroy → tauri.conf.json の設定から再作成する。WebView2 プロセス
                            // 自身が応答不能な場合、reload メッセージが届かずこの段階に到達する。
                            // PTY セッションは kill しない（既存挙動）。フロントは再マウント時に
                            // TerminalView.initialSessionId 経由で既存セッションに再 attach する。
                            //
                            // recreate_attempted は spawn 内タスクから成功/失敗に応じて書き戻す。
                            // 失敗時は 60s 後に false にリセットしてリトライ可能にし、成功までは
                            // 30s loop と相まって過度な連発を避けつつ復旧不能を防ぐ。
                            if !recreate_attempted.load(Ordering::Relaxed) && unresponsive_secs >= 95 {
                                recreate_attempted.store(true, Ordering::Relaxed);
                                // 自世代を確定して spawn 内に持ち込む。fetch_add は古い値を返すため +1。
                                let my_gen = recreate_generation.fetch_add(1, Ordering::Relaxed) + 1;
                                log::warn!(
                                    "[heartbeat] reload ineffective, attempting main webview recreate (unresponsive={}s gen={})",
                                    unresponsive_secs, my_gen
                                );
                                let recreate_handle = ping_handle.clone();
                                let recreate_attempted_inner = recreate_attempted.clone();
                                let recreate_generation_inner = recreate_generation.clone();
                                tauri::async_runtime::spawn(async move {
                                    let main_cfg = recreate_handle
                                        .config()
                                        .app
                                        .windows
                                        .iter()
                                        .find(|w| w.label == "main")
                                        .cloned();
                                    let Some(cfg) = main_cfg else {
                                        log::error!(
                                            "[heartbeat] recreate: main window config not found in tauri.conf.json"
                                        );
                                        // バックオフ後、世代一致時のみリトライ可能に戻す
                                        tokio::time::sleep(Duration::from_secs(60)).await;
                                        if recreate_generation_inner.load(Ordering::Relaxed) == my_gen {
                                            recreate_attempted_inner.store(false, Ordering::Relaxed);
                                        }
                                        return;
                                    };

                                    // 旧ウィンドウを destroy で強制破棄。close() は CloseRequested
                                    // イベント経由のソフトクローズで race の余地があるため避ける。
                                    if let Some(old) = recreate_handle.get_webview_window("main") {
                                        if let Err(e) = old.destroy() {
                                            log::error!("[heartbeat] recreate: destroy old window failed: {}", e);
                                        } else {
                                            log::info!("[heartbeat] recreate: old window destroyed");
                                        }
                                    }

                                    // label 解放を待つ
                                    tokio::time::sleep(Duration::from_millis(500)).await;

                                    // build を試行。WindowLabelAlreadyExists は label 解放前のため、
                                    // 1秒追加で待ってもう一度試す。
                                    let try_build = |handle: &tauri::AppHandle, cfg: &tauri::utils::config::WindowConfig| -> Result<tauri::WebviewWindow, String> {
                                        tauri::WebviewWindowBuilder::from_config(handle, cfg)
                                            .map_err(|e| format!("from_config: {}", e))?
                                            .build()
                                            .map_err(|e| format!("build: {}", e))
                                    };

                                    let result = match try_build(&recreate_handle, &cfg) {
                                        Ok(w) => Ok(w),
                                        Err(e) => {
                                            log::warn!("[heartbeat] recreate: first attempt failed ({}), retry after 1s", e);
                                            tokio::time::sleep(Duration::from_secs(1)).await;
                                            try_build(&recreate_handle, &cfg)
                                        }
                                    };

                                    match result {
                                        Ok(new_window) => {
                                            // tauri.conf.json で visible:false のため明示的に show する。
                                            // setup() (lib.rs の通常起動経路) と同じ振る舞いに揃える。
                                            if let Err(e) = new_window.show() {
                                                log::error!("[heartbeat] recreate: show failed: {}", e);
                                            }
                                            if let Err(e) = new_window.set_focus() {
                                                log::warn!("[heartbeat] recreate: set_focus failed: {}", e);
                                            }
                                            log::info!("[heartbeat] recreate: main webview rebuilt and shown (gen={})", my_gen);
                                            // 成功確定後の dead-end 救済: 新窓のフロント bundle ロード
                                            // 失敗 / pong listener 登録到達前のエラーで pong が永久に
                                            // 戻らないケースに備え、300秒経っても pong 復帰しなければ
                                            // フラグを false に戻して再試行可能にする。
                                            // 通常は pong 復帰で即 false にリセットされる経路の方が
                                            // 先に走るため、このタイマーは保険として機能する。
                                            // 自世代と一致するときだけ書き戻し、別 recreate に巻き込まれないようにする。
                                            tokio::time::sleep(Duration::from_secs(300)).await;
                                            if recreate_generation_inner.load(Ordering::Relaxed) == my_gen
                                                && recreate_attempted_inner.load(Ordering::Relaxed)
                                            {
                                                log::warn!(
                                                    "[heartbeat] recreate: 300s elapsed without pong recovery (gen={}), allowing retry",
                                                    my_gen
                                                );
                                                recreate_attempted_inner.store(false, Ordering::Relaxed);
                                            }
                                        }
                                        Err(e) => {
                                            log::error!("[heartbeat] recreate: build failed: {}", e);
                                            // 失敗 → 60秒後にリトライ可能に戻す（連発を抑制）。
                                            // 自世代と一致するときだけ書き戻す。
                                            tokio::time::sleep(Duration::from_secs(60)).await;
                                            if recreate_generation_inner.load(Ordering::Relaxed) == my_gen {
                                                recreate_attempted_inner.store(false, Ordering::Relaxed);
                                                log::info!("[heartbeat] recreate: backoff elapsed (gen={}), retry allowed", my_gen);
                                            }
                                        }
                                    }
                                });
                            }
                            */
                        }
                        match ping_handle.emit("__webview-heartbeat-ping", serde_json::json!({ "ts": now_ms })) {
                            Ok(_) => {
                                if ping_pending_since.is_none() {
                                    ping_pending_since = Some(now_ms);
                                }
                            }
                            Err(e) => {
                                log::error!("[heartbeat] ping emit failed: {}", e);
                                ping_pending_since = None;
                                unresponsive_logged_until_secs = 0;
                            }
                        }
                    }
                });
            }

            // メインスレッド watchdog: run_on_main_thread に投げた閉包の実行遅延を計測し、
            // tao メインスレッド (= WebView2 への emit/IPC 配送を担う UI スレッド) の
            // ブロックを検出する。heartbeat の「webview unresponsive」だけでは
            // 「JS 側フリーズ」と「Rust メインスレッドブロック」を区別できないため、
            // ハング時にどちらかをログから切り分けられるようにする診断機構。
            {
                use std::sync::Arc;
                use std::sync::atomic::{AtomicU64, Ordering};
                use std::time::{Duration, Instant};

                // SystemTime は NTP 補正等で巻き戻り、blocked の誤検知を生むため、
                // 単調な Instant 起点の経過 ms で比較する。
                let watchdog_start = Instant::now();
                let elapsed_ms = move || watchdog_start.elapsed().as_millis() as u64;

                let main_ack_ms = Arc::new(AtomicU64::new(0));
                let watchdog_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut blocked_since: Option<u64> = None;
                    let mut last_blocked_log_ms: u64 = 0;
                    loop {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                        let sent = elapsed_ms();
                        let ack = main_ack_ms.clone();
                        if watchdog_handle
                            .run_on_main_thread(move || {
                                let _bc = main_thread_watch::enter(
                                    main_thread_watch::Activity::WatchdogProbe,
                                );
                                ack.store(elapsed_ms(), Ordering::Relaxed);
                            })
                            .is_err()
                        {
                            // アプリ終了中など。次周期で再試行する。
                            continue;
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let acked = main_ack_ms.load(Ordering::Relaxed);
                        if acked >= sent {
                            if let Some(since) = blocked_since.take() {
                                log::warn!(
                                    "[main-thread-watchdog] main thread recovered after {}s",
                                    elapsed_ms().saturating_sub(since) / 1000
                                );
                            }
                            last_blocked_log_ms = 0;
                        } else {
                            let first_detection = blocked_since.is_none();
                            let since = *blocked_since.get_or_insert(sent);
                            let blocked_secs = elapsed_ms().saturating_sub(since) / 1000;
                            // ブロック初検知時のみ: UI スレッド ID をログし、プロセス全体の minidump を
                            // 1 回だけ書き出す。停止中のネイティブスタック (WebView2/wry/tray) を後で解析できる。
                            if first_detection {
                                #[cfg(target_os = "windows")]
                                {
                                    log::error!(
                                        "[main-thread-watchdog] UI thread id={} (minidump 内でこのスレッドのスタックを参照)",
                                        main_thread_watch::ui_thread_id()
                                    );
                                    if let Ok(dir) = watchdog_handle.path().app_log_dir() {
                                        let _ = std::fs::create_dir_all(&dir);
                                        let path = dir.join(format!("oretachi-hang-{}.dmp", since));
                                        main_thread_watch::write_hang_minidump_once(path);
                                    }
                                }
                            }
                            // 継続ブロック中の連続出力は 55 秒に 1 回へ抑制（初回は即時）
                            if elapsed_ms().saturating_sub(last_blocked_log_ms) >= 55_000 {
                                last_blocked_log_ms = elapsed_ms();
                                // ブロック中の UI スレッドの「最後のブレッドクラム」を併記する。
                                // label=="idle" なら停止はネイティブ event loop 側 (WebView2/wry/tray)、
                                // それ以外なら当該同期コマンド内での停止と切り分けられる。
                                let bc = main_thread_watch::snapshot();
                                log::error!(
                                    "[main-thread-watchdog] tao main thread blocked for {}s; last main-thread activity: {} (running {}ms) (run_on_main_thread closure not executed within 5s)",
                                    blocked_secs, bc.label, bc.age_ms
                                );
                            }
                        }
                    }
                });
            }

            // 通常モード: MCP サーバー起動 + ウィンドウ表示
            if mcp_enabled {
                let (mcp_port, mcp_remote_access) = {
                    let s = settings_manager.get();
                    (s.mcp_port, s.mcp_remote_access)
                };
                mcp_server::start_mcp_server(app.handle().clone(), mcp_port, mcp_remote_access);
            }

            if let Some(window) = app.get_webview_window("main") {
                // WebView2 ネイティブ診断イベント (ProcessFailed / NewBrowserVersionAvailable) を購読する。
                #[cfg(target_os = "windows")]
                subscribe_webview2_diagnostics(&window);
                let _ = window.show();
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(move |app_handle, event| {
        // RunEvent ハンドラは UI スレッドで走る。Guard の Drop で復元するため、ここを抜けると
        // ブレッドクラムは直前 (通常 idle) に戻る。RunEvent ディスパッチ「中」に停止した場合のみ
        // ブレッドクラムが run-event のまま残り、イベント待ち「中」の停止 (= idle) と区別できる。
        let _bc = main_thread_watch::enter(main_thread_watch::Activity::RunEvent);

        // UI スレッド起因のイベントを可視化する (フリーズ直前の操作を追える)。
        // 高頻度イベント (Moved/Resized/CursorMoved/MainEventsCleared 等) は意図的に除外する:
        // 無条件 DEBUG ログはログ肥大＋UI スレッドのログ I/O が新たなスタール要因になるため。
        match &event {
            tauri::RunEvent::Ready => log::debug!("[run-event] Ready"),
            tauri::RunEvent::Resumed => log::debug!("[run-event] Resumed"),
            tauri::RunEvent::ExitRequested { code, .. } => {
                log::debug!("[run-event] ExitRequested code={:?}", code)
            }
            tauri::RunEvent::WindowEvent { label, event, .. } => match event {
                tauri::WindowEvent::CloseRequested { .. } => {
                    log::debug!("[run-event] WindowEvent[{}] CloseRequested", label)
                }
                tauri::WindowEvent::Destroyed => {
                    log::debug!("[run-event] WindowEvent[{}] Destroyed", label);
                    // 表示中ロックを解除する。ビューア側の JS からも release を送っているが、
                    // webview がハングしていると送れないためネイティブ側でも必ず落とす。
                    app_handle
                        .state::<artifact_lock::ArtifactOpenRegistry>()
                        .release_window(label);
                    // アプリの常駐ウィンドウ（appinst-*）が外から壊れたら、起動レジストリからも外す
                    app_instance::on_window_destroyed(app_handle, label);
                    // メインウィンドウが破棄されたら、残っている付随ウィンドウ
                    // (artifact-* / codereview-* / sub-* / tray-popup) を道連れで破棄する。
                    // アーティファクトウィンドウはサブウィンドウ/トレイポップアップからも
                    // 開けるが、それらのウィンドウマップはウィンドウごとのモジュール状態
                    // なのでメイン側の JS シャットダウン処理からは閉じられない。1枚でも
                    // 残るとアプリが終了せず、孤児 WebView2 プロセスも残る。
                    // 注意: heartbeat の「main を destroy → 再作成」復旧経路 (現在は
                    // 無効化済み) を再度有効にする場合、その destroy でもここが走って
                    // 付随ウィンドウを巻き添えにするため、シャットダウン中かどうかの
                    // フラグで分岐させる必要がある。
                    if label == "main" {
                        for (aux_label, aux) in app_handle.webview_windows() {
                            if aux_label == "main" {
                                continue;
                            }
                            log::info!("[shutdown] destroying leftover window: {}", aux_label);
                            if let Err(e) = aux.destroy() {
                                log::warn!(
                                    "[shutdown] destroy failed for {}: {}",
                                    aux_label,
                                    e
                                );
                            }
                        }
                    }
                }
                tauri::WindowEvent::Focused(focused) => {
                    log::debug!("[run-event] WindowEvent[{}] Focused={}", label, focused)
                }
                tauri::WindowEvent::ThemeChanged(theme) => {
                    log::debug!("[run-event] WindowEvent[{}] ThemeChanged={:?}", label, theme)
                }
                // Moved/Resized/ScaleFactorChanged/CursorMoved 等の高頻度イベントは除外
                _ => {}
            },
            _ => {}
        }

        if let tauri::RunEvent::Exit = event {
            // ① MCP を最優先で停止し、ポート解放を有界に待つ。
            //    stop_and_wait は serve future 完了（= TcpListener drop = ポート解放）まで待つ。
            //    PTY kill が長引いてもポートは先に確実に解放されるため、再起動時の
            //    「固定ポートが掴まれたまま bind 失敗 → 停止中」を防ぐ。
            //    Exit 時点で tokio ランタイムは生存しており block_on は安全（有界 timeout で必ず復帰）。
            if mcp_enabled {
                let mcp_manager = app_handle.state::<mcp_server::McpServerManager>();
                let released = tauri::async_runtime::block_on(
                    mcp_manager.stop_and_wait(std::time::Duration::from_millis(1500)),
                );
                if !released {
                    log::warn!("[exit] MCP stop_and_wait timed out; port may still be held");
                }
                mcp_server::cleanup_port_file(app_handle);
            }

            // ② PTY セッションを終了時専用の高速経路で kill（並列 + 有界 deadline）。
            let pty_manager = app_handle.state::<PtyManager>();
            pty_manager.kill_all_fast("app-exit");

            // ③ ファイルシステムウォッチャーを停止。
            let fs_watcher = app_handle.state::<FsWatcherManager>();
            fs_watcher.stop_all();
        }
    });
}

#[cfg(test)]
mod artifact_state_tests {
    use super::*;

    /// `tokio` に `macros` / `rt` feature が無く `#[tokio::test]` が使えないので、
    /// 同期テストの中から `tauri::async_runtime::block_on` で回す（event_db と同じ）。
    fn block_on<F: std::future::Future<Output = T>, T>(f: F) -> T {
        tauri::async_runtime::block_on(f)
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oretachi-artifact-state-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    fn read_state(dir: &std::path::Path, id: &str) -> Option<serde_json::Value> {
        std::fs::read_to_string(artifact_state_path(dir, id))
            .ok()
            .map(|raw| serde_json::from_str(&raw).expect("valid json"))
    }

    fn set_memory(dir: &std::path::Path, id: &str, memory: Option<serde_json::Value>) {
        let memory = validate_artifact_memory(memory).expect("valid memory");
        block_on(write_artifact_memory(dir.to_path_buf(), id, memory, None)).expect("update");
    }

    fn set_pinned(dir: &std::path::Path, id: &str, pinned: bool) {
        block_on(update_artifact_state(dir.to_path_buf(), id, move |obj| {
            if pinned {
                obj.insert("pinned".to_string(), serde_json::Value::Bool(true));
            } else {
                obj.remove("pinned");
            }
            Ok(())
        }))
        .expect("update");
    }

    /// アプリ（`app` マーカー付き）のメモリは、ビューア / Web ビューアの共通の入口
    /// （`set_artifact_memory_in`）で拒否する。通常のアーティファクトは従来どおり書ける
    #[test]
    fn viewer_memory_write_is_rejected_for_app_artifacts() {
        let dir = test_dir("app-memory");
        std::fs::write(
            dir.join("plain.json"),
            r#"{"id":"plain","type":"application/vnd.ant.react","title":"t","content":"const k = \"app\";","created_at":1,"updated_at":1}"#,
        )
        .expect("write plain");
        std::fs::write(
            dir.join("appy.json"),
            r#"{"id":"appy","type":"application/vnd.ant.react","title":"t","content":"c","app":{"name":"x"},"created_at":1,"updated_at":1}"#,
        )
        .expect("write app");

        let mem = Some(serde_json::json!({ "k": 1 }));
        assert!(block_on(set_artifact_memory_in(dir.clone(), "plain", mem.clone())).expect("plain").is_some());

        let err = block_on(set_artifact_memory_in(dir.clone(), "appy", mem.clone())).expect_err("app is rejected");
        assert!(err.contains("アプリ"), "{}", err);
        // リセット（null）も同じく拒否。サイドカーは作られない
        assert!(block_on(set_artifact_memory_in(dir.clone(), "appy", None)).is_err());
        assert!(read_state(&dir, "appy").is_none());
    }

    /// メモリーとピン止めは同じサイドカーの別キーなので、片方の更新で他方が消えてはいけない
    #[test]
    fn memory_and_pinned_coexist_in_one_sidecar() {
        let dir = test_dir("coexist");
        set_pinned(&dir, "a", true);
        set_memory(&dir, "a", Some(serde_json::json!({ "name": "taro" })));

        let state = read_state(&dir, "a").expect("sidecar exists");
        assert_eq!(state["pinned"], serde_json::json!(true));
        assert_eq!(state["memory"], serde_json::json!({ "name": "taro" }));

        // メモリーのリセットでピン止めは残る
        set_memory(&dir, "a", None);
        let state = read_state(&dir, "a").expect("sidecar exists");
        assert_eq!(state["pinned"], serde_json::json!(true));
        assert!(state.get("memory").is_none());
    }

    /// 既定値だけになったサイドカーはファイルごと消える（ゴミを残さない）
    #[test]
    fn sidecar_is_removed_when_all_keys_are_default() {
        let dir = test_dir("cleanup");
        set_memory(&dir, "a", Some(serde_json::json!({ "k": 1 })));
        assert!(artifact_state_path(&dir, "a").exists());

        set_memory(&dir, "a", None);
        assert!(!artifact_state_path(&dir, "a").exists());
    }

    /// 壊れたサイドカーは既定値扱いで作り直す（読めないだけで保存を失敗させない）
    #[test]
    fn broken_sidecar_is_rebuilt() {
        let dir = test_dir("broken");
        std::fs::write(artifact_state_path(&dir, "a"), "not json").expect("write");
        set_memory(&dir, "a", Some(serde_json::json!({ "k": 1 })));
        assert_eq!(
            read_state(&dir, "a").expect("sidecar exists")["memory"],
            serde_json::json!({ "k": 1 })
        );
    }

    #[test]
    fn memory_must_be_an_object() {
        assert!(validate_artifact_memory(Some(serde_json::json!("x"))).is_err());
        assert!(validate_artifact_memory(Some(serde_json::json!([1, 2]))).is_err());
        assert_eq!(
            validate_artifact_memory(Some(serde_json::Value::Null)).expect("null is reset"),
            None
        );
        assert_eq!(validate_artifact_memory(None).expect("none is reset"), None);
    }

    #[test]
    fn memory_over_the_size_limit_is_rejected() {
        let big = "x".repeat(ARTIFACT_MEMORY_MAX_BYTES);
        assert!(validate_artifact_memory(Some(serde_json::json!({ "k": big }))).is_err());

        let ok = "x".repeat(1024);
        assert!(validate_artifact_memory(Some(serde_json::json!({ "k": ok }))).is_ok());
    }

    /// `expected_updated_at` を渡さない書き込みは後勝ちで通る（ビューア経由の保存と同じ扱い）
    #[test]
    fn store_write_without_expected_updated_at_overwrites() {
        let dir = test_dir("store-blind");
        set_memory(&dir, "a", Some(serde_json::json!({ "k": 1 })));
        set_memory(&dir, "a", Some(serde_json::json!({ "k": 2 })));
        assert_eq!(
            read_artifact_store(&dir, "a").0,
            Some(serde_json::json!({ "k": 2 }))
        );
    }

    /// `expected_updated_at` が現在値と食い違えばエラーになり、既存の内容は残る
    #[test]
    fn store_write_with_stale_expected_updated_at_is_rejected() {
        let dir = test_dir("store-conflict");
        let first = block_on(write_artifact_memory(
            dir.clone(),
            "a",
            Some(serde_json::json!({ "k": 1 })),
            None,
        ))
        .expect("first write");
        assert!(first > 0);
        assert_eq!(read_artifact_store(&dir, "a").1, first);

        // 現在値を渡せば通る
        let second = block_on(write_artifact_memory(
            dir.clone(),
            "a",
            Some(serde_json::json!({ "k": 2 })),
            Some(first),
        ))
        .expect("second write");

        // 採番は必ず前進する（同一ミリ秒に 2 回書いても値が同じにならない）
        assert!(second > first, "second={} first={}", second, first);

        // 古い値を渡すと弾かれ、内容は second のまま
        let err = block_on(write_artifact_memory(
            dir.clone(),
            "a",
            Some(serde_json::json!({ "k": 3 })),
            Some(first),
        ))
        .expect_err("stale expected_updated_at");
        assert!(err.contains("他から更新されています"), "{}", err);
        let (store, updated_at) = read_artifact_store(&dir, "a");
        assert_eq!(store, Some(serde_json::json!({ "k": 2 })));
        assert_eq!(updated_at, second);
    }

    /// 同一ミリ秒に連続で書いても `memoryUpdatedAt` は必ず進む。
    /// 進まないと、その間に割り込まれた更新を `expected_updated_at` が検知できない
    #[test]
    fn store_updated_at_is_strictly_increasing() {
        let dir = test_dir("store-monotonic");
        let mut prev = 0;
        for i in 0..50 {
            let stamp = block_on(write_artifact_memory(
                dir.clone(),
                "a",
                Some(serde_json::json!({ "k": i })),
                None,
            ))
            .expect("write");
            assert!(stamp > prev, "stamp={} prev={}", stamp, prev);
            prev = stamp;
        }
    }

    /// まだ一度も書かれていないストアは `(None, 0)`。`expected_updated_at = 0` で初回書き込みできる
    #[test]
    fn store_read_defaults_to_empty_and_zero() {
        let dir = test_dir("store-empty");
        assert_eq!(read_artifact_store(&dir, "a"), (None, 0));
        block_on(write_artifact_memory(
            dir.clone(),
            "a",
            Some(serde_json::json!({ "k": 1 })),
            Some(0),
        ))
        .expect("first write with expected 0");

        // ピン止めだけのサイドカーも「ストアは未作成」扱い
        let dir2 = test_dir("store-pinned-only");
        set_pinned(&dir2, "a", true);
        assert_eq!(read_artifact_store(&dir2, "a"), (None, 0));
    }

    /// 転送で引き継ぐのはメモリーだけ。ピン止めは転送先スコープのローカルな並び順なので拾わない
    #[test]
    fn read_state_memory_picks_only_memory() {
        let dir = test_dir("read-memory");
        set_pinned(&dir, "a", true);
        set_memory(&dir, "a", Some(serde_json::json!({ "name": "taro" })));
        assert_eq!(
            read_state_memory(&artifact_state_path(&dir, "a")),
            Some(serde_json::json!({ "name": "taro" }))
        );

        // ピン止めだけのサイドカー / 存在しないサイドカーは None
        set_memory(&dir, "a", None);
        assert_eq!(read_state_memory(&artifact_state_path(&dir, "a")), None);
        assert_eq!(read_state_memory(&artifact_state_path(&dir, "missing")), None);
    }
}
