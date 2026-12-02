//! ui —— Névé 主界面（GPUI + gpui-component）
//!
//! 布局依据 `docs/UI设计规范.md` §3：顶栏 + 常驻侧栏 + 内容区 + 详情区。
//! 颜色一律取自 `ui::theme` 投影后的语义令牌（`cx.theme().colors.*`），
//! 不在页面里硬编码 RGB，从而保证昼夜主题、对比度与后续皮肤能力一致。
//!
//! 视图模型与交互动作在此聚合；core 层只提供纯逻辑与文件操作。

pub mod glass;
pub mod mpv_preview;
mod theme;
pub mod tray_menu;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, BoxShadow, Context, Div, ElementId, Entity, FontWeight, Hsla, ImageSource,
    IntoElement, ObjectFit, ParentElement as _, PathPromptOptions, Render, Resource, SharedString,
    Styled as _, Window, WindowBackgroundAppearance, WindowControlArea, div, img,
    linear_color_stop, linear_gradient, point, prelude::*, px,
};
// 仅非 Windows 分支需要：那里没有命中测试通道，只能自己接管拖动。
#[cfg(not(windows))]
use gpui_kit::MouseButton;
#[cfg(not(windows))]
use gpui_kit::component::InteractiveElementExt as _;

use crate::core::backup::{BackupManager, BackupRecord};
use crate::core::config::document::{
    self, ConfigFileFormat, ConfigFileView, ConfigLineKind, ConfigLineView, EffectiveState,
    PlayerConfigWorkspace,
};
use crate::core::config::report::PlayerConfigReport;
use crate::core::filters::{
    FilterCatalog, FilterEntry, FilterKind, scan_filters, toggle_line, toggle_profile,
};
use crate::core::players::{
    DetectedPlayer, detect_players, launch_player, open_directory, probe_version,
};
use crate::core::scripts::uosc::{
    UoscOptionValue, UoscStatus, install_uosc, read_uosc_values, uosc_status, update_uosc,
};
use crate::core::scripts::{
    DependencyIssue, ScriptEntry, disable_script, enable_script, list_scripts, scan_dependencies,
};
use crate::core::skins::{PlaybackState, SkinPreset, apply_skin, scan_skins};
use crate::core::sync::{ConflictPolicy, SyncKind, SyncPlan, apply_sync, plan_script_sync};

use mpv_preview::PreviewTone;

pub use theme::set_appearance as apply_theme;

use crate::core::appearance::{
    Accent, Appearance, FontChoice, Material, TabLayout, TitlebarPosition,
};

// ---------------------------------------------------------------------------
// 视图模型
// ---------------------------------------------------------------------------

/// 单个播放器的面板视图模型
#[derive(Clone)]
pub struct PlayerPanel {
    pub name: String,
    pub kind_label: String,
    pub exe_path: String,
    pub version: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub config_dir_label: String,
    pub portable: bool,
    pub uosc: UoscStatus,
    pub scripts: Vec<ScriptEntry>,
    pub deps: Vec<DependencyIssue>,
    pub report: PlayerConfigReport,
    pub options: Option<Vec<UoscOptionValue>>,
    pub options_warning: Option<String>,
    pub undo_available: usize,
}

impl PlayerPanel {
    /// 该播放器待处理的事项数：依赖缺失 + 配置冲突 + 警告。
    fn issue_count(&self) -> usize {
        let dep = self.deps.len();
        let conflict = self.report.input_conflicts.len() + self.report.value_conflicts.len();
        let warn = self.report.warnings.len() + usize::from(self.options_warning.is_some());
        dep + conflict + warn
    }
}

/// 由检测结果构建全部面板
pub fn build_panels(players: &[DetectedPlayer]) -> Vec<PlayerPanel> {
    let reports = crate::core::config::report::scan_player_configs(players);
    let mut panels = Vec::new();
    for player in players {
        let config_dir = player.config_dir.clone();
        let report = reports
            .iter()
            .find(|r| r.player_name == player.name)
            .cloned()
            .unwrap_or_default();
        let (uosc, scripts, deps, options, options_warning) = match &config_dir {
            Some(dir) => {
                let status = uosc_status(dir);
                let scripts = list_scripts(dir);
                let deps = scan_dependencies(dir);
                let (options, warning) = if status.installed {
                    match read_uosc_values(dir) {
                        Ok(values) => (Some(values), None),
                        Err(e) => (None, Some(e)),
                    }
                } else {
                    (None, None)
                };
                (status, scripts, deps, options, warning)
            }
            None => (
                UoscStatus {
                    installed: false,
                    install_dir: PathBuf::new(),
                    commit: None,
                    conf_exists: false,
                },
                Vec::new(),
                Vec::new(),
                None,
                None,
            ),
        };
        let undo_available = BackupManager::with_default_root().list("uosc.conf").len();
        panels.push(PlayerPanel {
            name: player.name.clone(),
            kind_label: player.kind.display_name(),
            exe_path: player.exe_path.display().to_string(),
            version: player.version.clone(),
            config_dir_label: config_dir
                .as_ref()
                .map(|c| c.display().to_string())
                .unwrap_or_else(|| "未找到配置目录".to_string()),
            portable: player.is_portable(),
            config_dir,
            uosc,
            scripts,
            deps,
            report,
            options,
            options_warning,
            undo_available,
        });
    }
    panels
}

/// 脚本 / 滤镜 / 皮肤 / 备份页共用的派生数据。
///
/// 全部由「只读扫描 + 只读列举」得到，`AppShell::new` 与每次写后 `refresh()` 都走这里，
/// 避免四个页面各自读盘、状态互相打架。写操作一律经 core 层的 `BackupManager`。
struct DerivedViews {
    filter_catalogs: Vec<FilterCatalog>,
    skin_presets: Vec<SkinPreset>,
    backup_records: Vec<BackupRecord>,
    backup_operations: Vec<String>,
}

impl DerivedViews {
    fn load(players: &[DetectedPlayer]) -> Self {
        let filter_catalogs = players
            .iter()
            .map(|player| match player.config_dir.as_deref() {
                Some(dir) => scan_filters(dir),
                None => FilterCatalog::unavailable(
                    Path::new(""),
                    "该播放器没有可用的配置目录，无法读取滤镜清单",
                ),
            })
            .collect();

        let backups = BackupManager::with_default_root();
        Self {
            filter_catalogs,
            skin_presets: scan_skins(players),
            backup_operations: backups.list_operations(),
            backup_records: backups.list_all(),
        }
    }
}

// ---------------------------------------------------------------------------
// 操作反馈
// ---------------------------------------------------------------------------

/// 反馈语义。依据规范 §5：成功/失败提示必须包含可理解结果，且状态不单靠颜色表达。
#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Info,
    Success,
    Warning,
    Error,
}

impl StatusKind {
    fn glyph(self) -> &'static str {
        match self {
            StatusKind::Info => "•",
            StatusKind::Success => "✓",
            StatusKind::Warning => "!",
            StatusKind::Error => "×",
        }
    }

    fn color(self, cx: &App) -> Hsla {
        let c = &cx.theme().colors;
        match self {
            StatusKind::Info => c.muted_foreground,
            StatusKind::Success => c.success,
            StatusKind::Warning => c.warning,
            StatusKind::Error => c.danger,
        }
    }
}

#[derive(Clone)]
struct StatusMessage {
    kind: StatusKind,
    text: String,
}

impl StatusMessage {
    fn success(text: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Success,
            text: text.into(),
        }
    }

    fn warning(text: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Warning,
            text: text.into(),
        }
    }

    fn info(text: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Info,
            text: text.into(),
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            kind: StatusKind::Error,
            text: text.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// 页面
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Players,
    Scripts,
    /// 视频滤镜 / GLSL 着色器 / mpv.conf 配置组的注释式切换。
    Filters,
    Skins,
    Configs,
    Backup,
    Settings,
    /// 玻璃实验室：实时调参 + 五种预设的对照展示。
    GlassLab,
}

impl Page {
    const ALL: [Page; 9] = [
        Page::Overview,
        Page::Players,
        Page::Scripts,
        Page::Filters,
        Page::Skins,
        Page::Configs,
        Page::Backup,
        Page::Settings,
        Page::GlassLab,
    ];

    fn label(self) -> &'static str {
        match self {
            Page::Overview => "概览",
            Page::Players => "播放器",
            Page::Scripts => "脚本",
            Page::Filters => "滤镜",
            Page::Skins => "皮肤",
            Page::Configs => "配置",
            Page::Backup => "备份与同步",
            Page::Settings => "设置",
            Page::GlassLab => "玻璃实验室",
        }
    }

    /// 内容区页标题下的一句说明（规范 §3：页标题与一句说明）。
    fn description(self) -> &'static str {
        match self {
            Page::Overview => "检测结果、待处理事项与最近一次操作的汇总。",
            Page::Players => "所有使用 MPV 内核的播放器，及其配置目录与可管理内容。",
            Page::Scripts => "已安装脚本、启停开关、依赖关系与 uosc 专项管理。",
            Page::Filters => {
                "视频滤镜、GLSL 着色器与配置组：切换只注释目标行，写前备份、写后自检。"
            }
            Page::Skins => "按 uosc.conf 真实绘制 mpv 播放器 UI；选择并应用皮肤方案。",
            Page::Configs => {
                "按原文逐行查看 mpv.conf、input.conf 与脚本选项，注释与生效关系一目了然。"
            }
            Page::Backup => "写入前的备份批次、恢复入口与跨整合包同步计划。",
            Page::Settings => "外观、语言、音效、托盘、数据位置与系统集成。",
            Page::GlassLab => "实时调整液态玻璃参数，并对照五种预设的渲染结果。",
        }
    }
}

// ---------------------------------------------------------------------------
// 玻璃实验室参数
// ---------------------------------------------------------------------------

/// 实验室里可调的四个量。用枚举而不是闭包，是因为 `cx.listener` 要求
/// 捕获的东西 `'static + Copy`，函数指针/setter 混着写反而绕。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GlassParam {
    RefractionHeight,
    RefractionAmount,
    Frost,
    Dispersion,
}

impl GlassParam {
    const ALL: [Self; 4] = [
        Self::RefractionHeight,
        Self::RefractionAmount,
        Self::Frost,
        Self::Dispersion,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::RefractionHeight => "折射带宽度",
            Self::RefractionAmount => "折射强度",
            Self::Frost => "磨砂",
            Self::Dispersion => "色散",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::RefractionHeight => "边缘亮线的偏移 / 厚度",
            Self::RefractionAmount => "边缘亮线的条数与亮度",
            Self::Frost => "面层实度，越大越不透",
            Self::Dispersion => "边缘冷暖彩边",
        }
    }

    fn range(self) -> (f32, f32) {
        match self {
            Self::RefractionHeight => (0., 32.),
            _ => (0., 1.),
        }
    }

    fn step(self) -> f32 {
        match self {
            Self::RefractionHeight => 1.,
            _ => 0.01,
        }
    }

    fn read(self, spec: &glass::GlassSpec) -> f32 {
        match self {
            Self::RefractionHeight => spec.refraction_height,
            Self::RefractionAmount => spec.refraction_amount,
            Self::Frost => spec.frost,
            Self::Dispersion => spec.dispersion,
        }
    }

    fn write(self, spec: &mut glass::GlassSpec, value: f32) {
        match self {
            Self::RefractionHeight => spec.refraction_height = value,
            Self::RefractionAmount => spec.refraction_amount = value,
            Self::Frost => spec.frost = value,
            Self::Dispersion => spec.dispersion = value,
        }
    }

    fn display(self, value: f32) -> String {
        match self {
            Self::RefractionHeight => format!("{value:.0} px"),
            _ => format!("{:.0}%", value * 100.),
        }
    }
}

// ---------------------------------------------------------------------------
// 通用渲染构件
// ---------------------------------------------------------------------------

/// 卡片容器：液态玻璃材质。
///
/// 页面的薄封装：挑常规预设、取当前令牌，剩下交给 `ui::glass`。
/// 玻璃的四层（斜向渐变底 / 外缘描边 / 对称 inset 亮边 / 向下投影）与
/// 依据规范 §4.1 的取舍都写在 `src/ui/glass/resolve.rs` 和
/// `docs/液态玻璃组件库.md`，页面不再重复拼装。
fn card(cx: &App) -> Div {
    // 玻璃的四层（渐变底 / 亮边 / inset 高光 / 投影）统一由组件库解析，
    // 页面不再自己拼 BoxShadow；这里只负责挑参数与取令牌。
    let g = theme::current_glass(cx);
    let ratio = theme::appearance(cx).lightness_ratio();
    glass::card(&glass::GlassSpec::regular(), &g, ratio)
}

/// 滑杆值（0..100 的 f32）落到 `u8` 百分比上。
///
/// 滑杆步进是 1，理论上是整数；仍夹一次范围，免得浮点尾巴溢出 `u8`。
fn to_percent(value: f32) -> u8 {
    if value.is_finite() {
        value.clamp(0., 100.).round() as u8
    } else {
        0
    }
}

/// 分区小标题。
fn section_title(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .text_color(cx.theme().colors.muted_foreground)
        .child(text.into())
}

/// 分区之间的分隔线（同时提供留白）。
///
/// 用弱化的 `border`：皮肤里的分隔线是「玻璃上的细线」（#6A6A72 带透明度），
/// 直接铺满不透明边框会把卡片切成两块。
fn section_divider(cx: &App) -> Div {
    div()
        .pt_3()
        .border_t_1()
        .border_color(cx.theme().colors.border.opacity(0.45))
}

/// 小徽标。文字与底色配对，保证任意主题下对比度可读。
fn badge(label: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> Div {
    h_flex()
        .h(px(18.))
        .px_2()
        .items_center()
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .child(label.into())
}

/// 标题栏菜单。参考软件把 编辑 / 窗口 / 帮助 / 关于 放在左上角，
/// 这里保留同样的四项，动作接到已有能力上。
#[derive(Clone, Copy, PartialEq, Eq)]
enum TopMenu {
    Edit,
    Window,
    Help,
    About,
}

impl TopMenu {
    const ALL: [TopMenu; 4] = [
        TopMenu::Edit,
        TopMenu::Window,
        TopMenu::Help,
        TopMenu::About,
    ];

    fn label(&self) -> &'static str {
        match self {
            TopMenu::Edit => "编辑(E)",
            TopMenu::Window => "窗口(W)",
            TopMenu::Help => "帮助(H)",
            TopMenu::About => "关于(A)",
        }
    }
}

/// 标题栏上的图标按钮（面板开关 / 搜索 / 筛选）。
///
/// 用字形而不是图标组件：组件库的 SVG 图标在资源缺失时会渲染成空白，
/// 窗口控制按钮已经踩过一次，这里保持一致。
fn toolbar_icon(
    id: &'static str,
    glyph: &'static str,
    fg: Hsla,
    hover_bg: Hsla,
    hover_fg: Hsla,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui_kit::Stateful<Div> {
    h_flex()
        .id(ElementId::Name(SharedString::from(id)))
        .w(px(26.))
        .h(px(24.))
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .text_sm()
        .text_color(fg)
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
        .on_click(on_click)
        .child(glyph)
}

/// 材质到窗口背景外观的映射。窗口创建与运行时切换共用。
pub fn window_background(material: Material) -> WindowBackgroundAppearance {
    match material {
        // 自定义背景图也要保留合成：图片缺失或加载失败时窗口才不会整块变黑。
        Material::Off => WindowBackgroundAppearance::Opaque,
        Material::Transparent => WindowBackgroundAppearance::Transparent,
        Material::Acrylic | Material::Blur | Material::CustomImage => {
            WindowBackgroundAppearance::Blurred
        }
    }
}

/// 窗口控制按钮的动作。
#[derive(Clone, Copy)]
enum WindowAction {
    Minimize,
    ToggleMaximize,
    Close,
}

/// 自绘窗口控制按钮。
///
/// 不使用组件库 `TitleBar` 自带的控制按钮，是因为它依赖 SVG 图标资源；
/// 资源缺失时按钮只剩空白可点区域，用户会看不到关闭入口。
/// 这里用字形绘制，任何环境下都可见。
fn window_control(
    id: &'static str,
    glyph: &'static str,
    fg: Hsla,
    hover_bg: Hsla,
    hover_fg: Hsla,
    action: WindowAction,
) -> AnyElement {
    div()
        .id(ElementId::Name(SharedString::from(id)))
        .w(px(38.))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(fg)
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
        .on_click(move |_, window, cx| match action {
            WindowAction::Minimize => {
                // 托盘左键靠这个状态决定恢复还是最小化，见 ui::tray_menu。
                crate::ui::tray_menu::note_main_window_minimized(cx);
                window.minimize_window();
            }
            WindowAction::ToggleMaximize => window.zoom_window(),
            WindowAction::Close => window.remove_window(),
        })
        .child(glyph)
        .into_any_element()
}

/// 空状态：图标位 + 标题 + 说明 + 可选下一步动作。
fn empty_state(
    title: &'static str,
    hint: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> Div {
    let mut body = v_flex().items_center().gap_2().py_8().px_4();
    body = body.child(
        div()
            .text_color(cx.theme().colors.muted_foreground)
            .text_lg()
            .child("◍"),
    );
    body = body.child(
        div()
            .text_sm()
            .text_color(cx.theme().colors.foreground)
            .child(title),
    );
    body = body.child(
        div()
            .text_xs()
            .text_color(cx.theme().colors.muted_foreground)
            .child(hint.into()),
    );
    if let Some(action) = action {
        body = body.child(div().pt_2().child(action));
    }
    body
}

/// 统计卡：数值 + 标签 + 一句上下文。
fn stat_card(value: impl Into<SharedString>, label: &'static str, hint: String, cx: &App) -> Div {
    // 统计卡沿用卡片玻璃，但数值用强调色，把「数据」与「正文」分开层级。
    card(cx)
        .flex_1()
        .min_w_0()
        .gap_1()
        .p_3()
        .child(
            div()
                .text_xl()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(cx.theme().colors.primary)
                .child(value.into()),
        )
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().colors.foreground)
                .child(label),
        )
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().colors.muted_foreground)
                .child(hint),
        )
}

// ---------------------------------------------------------------------------
// 主页面实体
// ---------------------------------------------------------------------------

/// 配置页正在编辑的一项。输入框状态必须由 `Entity<InputState>` 承载，
/// 组件库要自己记录渲染后的 bounds 才能处理光标、选中与键盘事件。
#[derive(Clone)]
struct ConfigEdit {
    player_idx: usize,
    file_idx: usize,
    key: String,
    draft: Entity<InputState>,
}

pub struct AppShell {
    players: Vec<DetectedPlayer>,
    panels: Vec<PlayerPanel>,
    policy: ConflictPolicy,
    status: Option<StatusMessage>,
    page: Page,
    /// 外观设置：材质、明暗、字体、布局都在这里，改动即存盘并重投影。
    appearance: Appearance,
    /// 已展开完整脚本列表的播放器下标（默认只显示前几条）。
    expanded_scripts: Vec<usize>,
    /// 标题栏当前展开的菜单项。
    open_menu: Option<TopMenu>,
    /// 「背景不透明度」滑杆状态。
    ///
    /// 组件库的 `Slider` 要拖得动，必须自己记录渲染后的 bounds 才能把鼠标位置换算成值，
    /// 所以状态由 `Entity<SliderState>` 承载，界面只持有句柄。
    opacity_slider: Entity<SliderState>,
    /// 「明暗」滑杆状态。
    lightness_slider: Entity<SliderState>,
    /// 玻璃实验室当前参数：只影响实验室预览，不改全局外观，也不落盘。
    glass_spec: glass::GlassSpec,
    /// 当前选中的预设；微调参数后变成 `None`（自定义）。
    glass_preset: Option<glass::GlassPreset>,
    /// 配置页：各播放器的工作区（与 `panels` 下标对齐）。
    config_workspaces: Vec<PlayerConfigWorkspace>,
    /// 配置页：当前播放器 / 文件下标。
    config_player: usize,
    config_file: usize,
    /// 配置页：显示注释（含行尾说明与注释归属）。
    config_show_comments: bool,
    /// 配置页：只看配置项，隐藏注释与空行。
    config_entries_only: bool,
    /// 配置页：展开全部文件（script-opts 常有几十个）。
    config_all_files: bool,
    /// 配置页：展开超长文件的全部行。
    config_all_lines: bool,
    /// 配置页：正在编辑的项。
    config_edit: Option<ConfigEdit>,

    // --- 脚本页 ---
    /// 脚本页：当前查看的播放器下标（与 `panels` 对齐）。
    script_player: usize,

    // --- 滤镜页 ---
    /// 滤镜页：每个播放器一份滤镜全景（与 `panels` 对齐）。
    filter_catalogs: Vec<FilterCatalog>,
    /// 滤镜页：当前播放器下标。
    filter_player: usize,
    /// 滤镜页：当前分类标签。
    filter_tab: FilterKind,
    /// 滤镜页：超长清单是否展开。
    filter_all: bool,
    /// 滤镜页：只看已启用的条目。
    filter_enabled_only: bool,

    // --- 皮肤页 ---
    /// 皮肤页：按玩家与 uosc.conf 扫出的可用方案。
    skin_presets: Vec<SkinPreset>,
    /// 皮肤页：当前选中的方案下标。
    skin_selected: usize,
    /// 皮肤页：把皮肤写进哪个播放器的 mpv.conf。
    skin_player: usize,
    /// 皮肤预览当前套用的滤镜名（None = 原始画面）。
    preview_filter: Option<String>,
    /// 皮肤预览的画面色调（由滤镜名派生，也可手动挑）。
    preview_tone: PreviewTone,

    // --- 备份与同步页 ---
    /// 备份与同步页：全部备份记录（新 → 旧）。
    backup_records: Vec<BackupRecord>,
    /// 备份与同步页：操作分组名。
    backup_operations: Vec<String>,
    /// 备份与同步页：是否展开全部记录。
    backup_all: bool,
    /// 跨包同步：源 / 目标播放器下标。
    sync_src: usize,
    sync_dst: usize,
    /// 跨包同步：待同步的脚本名。
    sync_script_name: Option<String>,
    /// 跨包同步：只读计划预览，必须先生成才能执行。
    sync_plan: Option<SyncPlan>,
}

impl AppShell {
    pub fn new(
        players: Vec<DetectedPlayer>,
        panels: Vec<PlayerPanel>,
        appearance: Appearance,
        cx: &mut Context<Self>,
    ) -> Self {
        // 0..100 + step 1 = 1% 精度。SliderState 的默认值恰好如此，但这里显式
        // 写出来，免得日后组件库改默认值把精度悄悄放大。轨道 180px，
        // 1% ≈ 1.8px，鼠标可以逐 1% 拖动。
        let percent_slider = |value: u8| {
            SliderState::new()
                .min(0.)
                .max(100.)
                .step(1.)
                .default_value(f32::from(value))
        };
        let opacity_slider = cx.new(|_| percent_slider(appearance.background_opacity));
        let lightness_slider = cx.new(|_| percent_slider(appearance.lightness));
        // 拖到哪写到哪：Change 只改内存与主题，Release 才落盘——
        // 一次拖拽会连续发出上百个 Change，每次都写盘会拖垮交互。
        cx.subscribe(&opacity_slider, |this, _, event, cx| {
            let value = this.opacity_slider.read(cx).value().end();
            this.on_slider_change(cx, event, |appearance| {
                appearance.background_opacity = to_percent(value);
            });
        })
        .detach();
        cx.subscribe(&lightness_slider, |this, _, event, cx| {
            let value = this.lightness_slider.read(cx).value().end();
            this.on_slider_change(cx, event, |appearance| {
                appearance.lightness = to_percent(value);
            });
        })
        .detach();
        // 配置页与面板共用同一批检测结果；默认落在第一个真的有配置文件的播放器上。
        let config_workspaces = document::build_workspaces(&players);
        let config_player = config_workspaces
            .iter()
            .position(|workspace| !workspace.files.is_empty())
            .unwrap_or(0);
        let derived = DerivedViews::load(&players);
        // 有配置目录的播放器优先作为滤镜 / 皮肤 / 同步的默认目标。
        let first_with_config = players
            .iter()
            .position(|player| player.config_dir.is_some())
            .unwrap_or(0);
        let sync_dst = if players.len() > 1 {
            (first_with_config + 1) % players.len()
        } else {
            first_with_config
        };
        let sync_script_name = panels
            .get(first_with_config)
            .and_then(|panel| panel.scripts.first())
            .map(|script| script.name.clone());
        Self {
            players,
            panels,
            policy: ConflictPolicy::Skip,
            status: None,
            page: Page::Overview,
            appearance,
            expanded_scripts: Vec::new(),
            open_menu: None,
            opacity_slider,
            lightness_slider,
            glass_spec: glass::GlassSpec::regular(),
            glass_preset: Some(glass::GlassPreset::Regular),
            config_workspaces,
            config_player,
            config_file: 0,
            config_show_comments: true,
            config_entries_only: false,
            config_all_files: false,
            config_all_lines: false,
            config_edit: None,
            script_player: first_with_config,
            filter_catalogs: derived.filter_catalogs,
            filter_player: first_with_config,
            filter_tab: FilterKind::VideoFilter,
            filter_all: false,
            filter_enabled_only: false,
            skin_presets: derived.skin_presets,
            skin_selected: 0,
            skin_player: first_with_config,
            preview_filter: None,
            preview_tone: PreviewTone::Normal,
            backup_records: derived.backup_records,
            backup_operations: derived.backup_operations,
            backup_all: false,
            sync_src: first_with_config,
            sync_dst,
            sync_script_name,
            sync_plan: None,
        }
    }

    /// 重新扫描全部播放器并刷新面板（含配置工作区，编辑后必须走这里重读盘）。
    fn refresh(&mut self) {
        self.players = detect_players();
        self.panels = build_panels(&self.players);
        self.config_workspaces = document::build_workspaces(&self.players);
        let derived = DerivedViews::load(&self.players);
        self.filter_catalogs = derived.filter_catalogs;
        self.skin_presets = derived.skin_presets;
        self.backup_records = derived.backup_records;
        self.backup_operations = derived.backup_operations;
        self.clamp_config_selection();
        self.clamp_view_selection();
        // 文件已经变了，旧计划必须作废，避免拿过期行号 / 差异去写盘。
        self.sync_plan = None;
    }

    /// 播放器数量或方案数量变化后，把四个新页面的下标收回合法范围。
    fn clamp_view_selection(&mut self) {
        let players = self.panels.len();
        if players == 0 {
            self.script_player = 0;
            self.filter_player = 0;
            self.skin_player = 0;
            self.sync_src = 0;
            self.sync_dst = 0;
        } else {
            if self.script_player >= players {
                self.script_player = 0;
            }
            if self.filter_player >= players {
                self.filter_player = 0;
            }
            if self.skin_player >= players {
                self.skin_player = 0;
            }
            if self.sync_src >= players {
                self.sync_src = 0;
            }
            if self.sync_dst >= players {
                self.sync_dst = 0;
            }
            if players > 1 && self.sync_dst == self.sync_src {
                self.sync_dst = (self.sync_src + 1) % players;
            }
        }
        if self.skin_selected >= self.skin_presets.len() {
            self.skin_selected = 0;
        }
        // 同步脚本若已从源播放器消失，清掉选择，让用户重新挑。
        let still_there = self.panels.get(self.sync_src).is_some_and(|panel| {
            self.sync_script_name
                .as_ref()
                .is_some_and(|name| panel.scripts.iter().any(|script| &script.name == name))
        });
        if !still_there {
            self.sync_script_name = self
                .panels
                .get(self.sync_src)
                .and_then(|panel| panel.scripts.first())
                .map(|script| script.name.clone());
        }
    }

    /// 播放器/文件数量变化后把下标收回到合法范围，避免切换页面时索引越界。
    fn clamp_config_selection(&mut self) {
        if self.config_player >= self.config_workspaces.len() {
            self.config_player = 0;
        }
        let file_count = self
            .config_workspaces
            .get(self.config_player)
            .map(|workspace| workspace.files.len())
            .unwrap_or(0);
        if self.config_file >= file_count {
            self.config_file = 0;
        }
    }

    fn config_dir_of(&self, idx: usize) -> Option<PathBuf> {
        self.panels.get(idx).and_then(|p| p.config_dir.clone())
    }

    fn player_name(&self, idx: usize) -> String {
        self.panels
            .get(idx)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }

    fn rescan(&mut self, cx: &mut Context<Self>) {
        self.refresh();
        // 未检测到播放器时不用「成功」语气，避免把空结果包装成正常状态。
        self.status = Some(if self.panels.is_empty() {
            StatusMessage::warning("未检测到 MPV 内核播放器。安装播放器或整合包后重新扫描。")
        } else {
            StatusMessage::success(format!(
                "已重新扫描，发现 {} 个 MPV 内核播放器",
                self.panels.len()
            ))
        });
        cx.notify();
    }

    /// 不涉及窗口材质的设置改动（布局、字体、主题色等）。
    fn apply_without_window(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Appearance),
    ) {
        change(&mut self.appearance);
        theme::set_appearance(cx, self.appearance.clone());
        if let Err(error) = self.appearance.save() {
            self.status = Some(StatusMessage::warning(format!("外观设置保存失败：{error}")));
        }
        cx.notify();
    }

    /// 标题栏的「面板」图标：在侧栏与顶栏两种 Tab 布局之间切换。
    fn toggle_tab_layout(&mut self, cx: &mut Context<Self>) {
        let next = match self.appearance.tab_layout {
            TabLayout::Sidebar => TabLayout::TopBar,
            TabLayout::TopBar => TabLayout::Sidebar,
        };
        self.apply_without_window(cx, |appearance| appearance.tab_layout = next);
    }

    /// 改一项外观设置：立即重投影主题、同步窗口材质，并写回磁盘。
    ///
    /// 写盘失败不打断交互（用户正在拖滑杆），只在状态栏提示一次。
    fn update_appearance(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Appearance),
    ) {
        change(&mut self.appearance);
        theme::set_appearance(cx, self.appearance.clone());
        // 窗口材质是平台能力，改完要立刻同步给窗口。
        window.set_background_appearance(window_background(self.appearance.material));
        if let Err(error) = self.appearance.save() {
            self.status = Some(StatusMessage::warning(format!("外观设置保存失败：{error}")));
        }
        self.sync_sliders(window, cx);
        cx.notify();
    }

    /// 滑杆只改内存与主题，不落盘；松手（Release）时才写盘。
    fn on_slider_change(
        &mut self,
        cx: &mut Context<Self>,
        event: &SliderEvent,
        change: impl FnOnce(&mut Appearance),
    ) {
        change(&mut self.appearance);
        theme::set_appearance(cx, self.appearance.clone());
        if matches!(event, SliderEvent::Release(_))
            && let Err(error) = self.appearance.save()
        {
            self.status = Some(StatusMessage::warning(format!("外观设置保存失败：{error}")));
        }
        cx.notify();
    }

    /// 把外观值回写给滑杆，避免两处各说各话（例如配置被手工改过）。
    ///
    /// 只在值真的不同时才写：`set_value` 会 notify，无脑写会把自己拖进重绘循环。
    fn sync_sliders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opacity = f32::from(self.appearance.background_opacity);
        let lightness = f32::from(self.appearance.lightness);
        self.opacity_slider.update(cx, |slider, cx| {
            if (slider.value().end() - opacity).abs() > 0.5 {
                slider.set_value(opacity, window, cx);
            }
        });
        self.lightness_slider.update(cx, |slider, cx| {
            if (slider.value().end() - lightness).abs() > 0.5 {
                slider.set_value(lightness, window, cx);
            }
        });
    }

    fn install(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(dir) = self.config_dir_of(idx) else {
            return;
        };
        let name = self.player_name(idx);
        self.status = Some(match install_uosc(&dir) {
            Ok(msg) => StatusMessage::success(format!("{name}：{msg}")),
            Err(e) => StatusMessage::error(format!("{name} 安装失败：{e}")),
        });
        self.refresh();
        cx.notify();
    }

    fn update(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(dir) = self.config_dir_of(idx) else {
            return;
        };
        let name = self.player_name(idx);
        self.status = Some(match update_uosc(&dir) {
            Ok(msg) => StatusMessage::success(format!("{name}：{msg}")),
            Err(e) => StatusMessage::error(format!("{name} 更新失败：{e}")),
        });
        self.refresh();
        cx.notify();
    }

    fn undo_uosc_conf(&mut self, idx: usize, cx: &mut Context<Self>) {
        let name = self.player_name(idx);
        let backups = BackupManager::with_default_root();
        self.status = Some(match backups.restore_latest("uosc.conf") {
            Ok(record) => StatusMessage::success(format!(
                "{name}：已撤回 uosc.conf（{}）",
                record.original_path.display()
            )),
            Err(e) => StatusMessage::error(format!("{name} 撤回失败：{e}")),
        });
        self.refresh();
        cx.notify();
    }

    fn toggle_script(&mut self, idx: usize, script_idx: usize, cx: &mut Context<Self>) {
        let Some(script) = self.panels[idx].scripts.get(script_idx).cloned() else {
            return;
        };
        let action = if script.enabled {
            disable_script(&script).map(|_| "已禁用")
        } else {
            enable_script(&script).map(|_| "已启用")
        };
        self.status = Some(match action {
            Ok(verb) => StatusMessage::success(format!("{} {verb}", script.name)),
            Err(e) => StatusMessage::error(e),
        });
        self.refresh();
        cx.notify();
    }

    fn sync_script(
        &mut self,
        src_idx: usize,
        script_name: &str,
        dst_idx: usize,
        cx: &mut Context<Self>,
    ) {
        let (Some(src_dir), Some(dst_dir)) =
            (self.config_dir_of(src_idx), self.config_dir_of(dst_idx))
        else {
            return;
        };
        let dst_name = self.player_name(dst_idx);
        let plan = plan_script_sync(&src_dir, &dst_dir, script_name);
        self.status = Some(match plan {
            Ok(plan) => {
                let planned_new = plan.count(SyncKind::New);
                let planned_conflict = plan.count(SyncKind::Conflict);
                let backups = BackupManager::with_default_root();
                match apply_sync(&plan, self.policy, &backups) {
                    Ok(report) => {
                        let text = format!(
                            "{script_name} → {dst_name}（计划 新增{planned_new}/冲突{planned_conflict}）：写入 {}，跳过 {}，双份 {}，备份 {}",
                            report.written,
                            report.skipped,
                            report.kept_both,
                            report.backups.len()
                        );
                        if report.skipped > 0 {
                            StatusMessage::warning(text)
                        } else {
                            StatusMessage::success(text)
                        }
                    }
                    Err(e) => StatusMessage::error(format!("同步失败：{e}")),
                }
            }
            Err(e) => StatusMessage::error(format!("无法生成同步计划：{e}")),
        });
        self.refresh();
        cx.notify();
    }

    fn toggle_scripts_expanded(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(pos) = self.expanded_scripts.iter().position(|v| *v == idx) {
            self.expanded_scripts.remove(pos);
        } else {
            self.expanded_scripts.push(idx);
        }
        cx.notify();
    }

    fn cycle_policy(&mut self, cx: &mut Context<Self>) {
        self.policy = match self.policy {
            ConflictPolicy::Skip => ConflictPolicy::Overwrite,
            ConflictPolicy::Overwrite => ConflictPolicy::KeepBoth,
            ConflictPolicy::KeepBoth => ConflictPolicy::Skip,
        };
        self.status = Some(StatusMessage::info(format!(
            "{}（下次同步生效）",
            self.policy_label()
        )));
        cx.notify();
    }

    fn policy_label(&self) -> &'static str {
        match self.policy {
            ConflictPolicy::Skip => "冲突策略：跳过",
            ConflictPolicy::Overwrite => "冲突策略：覆盖",
            ConflictPolicy::KeepBoth => "冲突策略：保留双份",
        }
    }

    // -----------------------------------------------------------------------
    // 脚本页 / 滤镜页 / 皮肤页 / 备份与同步页的动作
    // -----------------------------------------------------------------------

    fn set_script_player(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.script_player = idx;
        cx.notify();
    }

    fn set_filter_player(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.filter_player = idx;
        self.filter_all = false;
        cx.notify();
    }

    fn set_filter_tab(&mut self, tab: FilterKind, cx: &mut Context<Self>) {
        self.filter_tab = tab;
        self.filter_all = false;
        cx.notify();
    }

    fn toggle_filter_enabled_only(&mut self, cx: &mut Context<Self>) {
        self.filter_enabled_only = !self.filter_enabled_only;
        self.filter_all = false;
        cx.notify();
    }

    fn toggle_filter_all(&mut self, cx: &mut Context<Self>) {
        self.filter_all = !self.filter_all;
        cx.notify();
    }

    /// 切换一条滤镜菜单行：只注释 / 取消注释目标行，写前备份，写后往返自检。
    fn toggle_filter_entry(&mut self, entry_idx: usize, cx: &mut Context<Self>) {
        let Some(catalog) = self.filter_catalogs.get(self.filter_player) else {
            return;
        };
        if let Some(error) = catalog.error.clone() {
            self.status = Some(StatusMessage::warning(error));
            cx.notify();
            return;
        }
        let Some(entry) = catalog.entries.get(entry_idx).cloned() else {
            return;
        };
        // 菜单行也可能来自 mpv.conf（配置组用），按来源精确定位文件。
        let file = if entry.source.eq_ignore_ascii_case("input.conf") {
            catalog.input_path.clone()
        } else {
            catalog.mpv_path.clone()
        };
        let name = entry.name.clone();
        let enabling = !entry.enabled;
        let backups = BackupManager::with_default_root();
        let result = toggle_line(&file, entry.line_no, enabling, &backups);
        self.status = Some(match result {
            Ok(_) => StatusMessage::success(format!(
                "{name} 已{}（已备份，可在「备份与同步」页撤回）",
                if enabling { "启用" } else { "停用" }
            )),
            Err(e) => StatusMessage::error(e),
        });
        if self
            .status
            .as_ref()
            .is_some_and(|s| s.kind == StatusKind::Success)
        {
            // 启用时把预览切到这条滤镜，让「切换滤镜」立刻看得见效果。
            self.preview_tone = PreviewTone::for_filter(&name);
            self.preview_filter = enabling.then_some(name);
            self.refresh();
        }
        cx.notify();
    }

    /// 切换一个 `[Profile]` 配置组：改 `profile=XXX` 行，没有就追加。
    fn toggle_filter_profile(&mut self, profile_idx: usize, cx: &mut Context<Self>) {
        let Some(catalog) = self.filter_catalogs.get(self.filter_player) else {
            return;
        };
        if let Some(error) = catalog.error.clone() {
            self.status = Some(StatusMessage::warning(error));
            cx.notify();
            return;
        }
        let Some(profile) = catalog.profiles.get(profile_idx).cloned() else {
            return;
        };
        let mpv_path = catalog.mpv_path.clone();
        let name = profile.name.clone();
        let enabling = !profile.enabled;
        let backups = BackupManager::with_default_root();
        let result = toggle_profile(&mpv_path, &name, enabling, &backups);
        self.status = Some(match result {
            Ok(_) => StatusMessage::success(format!(
                "配置组 [{name}] 已{}（已备份）",
                if enabling { "启用" } else { "停用" }
            )),
            Err(e) => StatusMessage::error(e),
        });
        if self
            .status
            .as_ref()
            .is_some_and(|s| s.kind == StatusKind::Success)
        {
            self.refresh();
        }
        cx.notify();
    }

    /// 撤回某个配置文件最近一次写入（滤镜页的「撤回」按钮）。
    fn undo_operation(&mut self, operation: String, cx: &mut Context<Self>) {
        let backups = BackupManager::with_default_root();
        self.status = Some(match backups.restore_latest(&operation) {
            Ok(record) => StatusMessage::success(format!(
                "已撤回 {operation} 最近一次写入（{}）",
                record.original_path.display()
            )),
            Err(e) => StatusMessage::warning(e),
        });
        self.refresh();
        cx.notify();
    }

    /// 把某条滤镜带进皮肤预览，并跳到皮肤页看画面色调变化。
    fn preview_filter_entry(&mut self, entry_idx: usize, cx: &mut Context<Self>) {
        let Some(name) = self
            .filter_catalogs
            .get(self.filter_player)
            .and_then(|catalog| catalog.entries.get(entry_idx))
            .map(|entry| entry.name.clone())
        else {
            return;
        };
        self.preview_tone = PreviewTone::for_filter(&name);
        self.preview_filter = Some(name);
        self.page = Page::Skins;
        cx.notify();
    }

    fn set_preview_tone(&mut self, tone: PreviewTone, cx: &mut Context<Self>) {
        self.preview_tone = tone;
        self.preview_filter = None;
        cx.notify();
    }

    fn select_skin(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.skin_selected = idx;
        cx.notify();
    }

    fn set_skin_player(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.skin_player = idx;
        cx.notify();
    }

    /// 应用皮肤：uosc 需要 `osc=no`，内置 OSC 则注释掉该行；绝不删用户文件。
    fn apply_selected_skin(&mut self, cx: &mut Context<Self>) {
        let Some(preset) = self.skin_presets.get(self.skin_selected).cloned() else {
            return;
        };
        let Some(dir) = self.config_dir_of(self.skin_player) else {
            self.status = Some(StatusMessage::warning("目标播放器没有可用的配置目录"));
            cx.notify();
            return;
        };
        let mpv_path = dir.join("mpv.conf");
        if !mpv_path.is_file() {
            self.status = Some(StatusMessage::warning(format!(
                "找不到 {}，无法应用皮肤",
                mpv_path.display()
            )));
            cx.notify();
            return;
        }
        let backups = BackupManager::with_default_root();
        self.status = Some(match apply_skin(&mpv_path, preset.kind, &backups) {
            Ok(Some(_)) => {
                StatusMessage::success(format!("已应用「{}」：{}", preset.name, preset.kind.hint()))
            }
            Ok(None) => StatusMessage::info(format!(
                "「{}」所需的 osc 设置已是目标状态，无需写盘",
                preset.name
            )),
            Err(e) => StatusMessage::error(e),
        });
        self.refresh();
        cx.notify();
    }

    fn toggle_backup_all(&mut self, cx: &mut Context<Self>) {
        self.backup_all = !self.backup_all;
        cx.notify();
    }

    /// 恢复一条备份。恢复本身也是写入，所以先把当前状态另存一份，保证恢复可撤回。
    fn restore_backup(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(record) = self.backup_records.get(idx).cloned() else {
            return;
        };
        let backups = BackupManager::with_default_root();
        let undo = if record.original_path.is_file() {
            backups
                .backup_file(
                    &format!("restore-{}", record.operation),
                    &record.original_path,
                )
                .ok()
        } else {
            None
        };
        let extra = if undo.is_some() {
            "（恢复前的状态已另存备份，可再次撤回）"
        } else {
            "（原文件此前不存在，本次恢复无法再撤回）"
        };
        self.status = Some(match backups.restore(&record) {
            Ok(()) => {
                StatusMessage::success(format!("已恢复 {}{extra}", record.original_path.display()))
            }
            Err(e) => StatusMessage::error(e),
        });
        self.refresh();
        cx.notify();
    }

    fn refresh_backups(&mut self, cx: &mut Context<Self>) {
        let backups = BackupManager::with_default_root();
        self.backup_operations = backups.list_operations();
        self.backup_records = backups.list_all();
        self.status = Some(StatusMessage::info(format!(
            "已刷新，共 {} 条备份记录",
            self.backup_records.len()
        )));
        cx.notify();
    }

    /// 脚本页「同步到其它播放器」：带入源播放器与脚本，跳到备份与同步页。
    fn open_sync_for_script(
        &mut self,
        player_idx: usize,
        script_name: String,
        cx: &mut Context<Self>,
    ) {
        self.sync_src = player_idx;
        self.sync_script_name = Some(script_name);
        if self.panels.len() > 1 && self.sync_dst == self.sync_src {
            self.sync_dst = (self.sync_src + 1) % self.panels.len();
        }
        self.sync_plan = None;
        self.page = Page::Backup;
        self.status = Some(StatusMessage::info("已带入脚本，先生成同步计划再执行"));
        cx.notify();
    }

    fn set_sync_src(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.sync_src = idx;
        self.sync_script_name = self
            .panels
            .get(idx)
            .and_then(|panel| panel.scripts.first())
            .map(|script| script.name.clone());
        self.sync_plan = None;
        cx.notify();
    }

    fn set_sync_dst(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.sync_dst = idx;
        self.sync_plan = None;
        cx.notify();
    }

    fn set_sync_script(&mut self, name: String, cx: &mut Context<Self>) {
        self.sync_script_name = Some(name);
        self.sync_plan = None;
        cx.notify();
    }

    /// 只读生成同步计划；执行前必须先看差异，避免盲写。
    fn build_sync_plan(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.sync_script_name.clone() else {
            self.status = Some(StatusMessage::warning("先选择要同步的脚本"));
            cx.notify();
            return;
        };
        if self.sync_src == self.sync_dst {
            self.status = Some(StatusMessage::warning("源播放器与目标播放器不能相同"));
            cx.notify();
            return;
        }
        let (Some(src_dir), Some(dst_dir)) = (
            self.config_dir_of(self.sync_src),
            self.config_dir_of(self.sync_dst),
        ) else {
            self.status = Some(StatusMessage::warning("源或目标播放器没有可用的配置目录"));
            cx.notify();
            return;
        };
        let src_name = self.player_name(self.sync_src);
        let dst_name = self.player_name(self.sync_dst);
        match plan_script_sync(&src_dir, &dst_dir, &name) {
            Ok(plan) => {
                self.status = Some(StatusMessage::info(format!(
                    "计划已生成：{src_name} → {dst_name}，新增 {} / 一致 {} / 冲突 {}",
                    plan.count(SyncKind::New),
                    plan.count(SyncKind::Identical),
                    plan.count(SyncKind::Conflict)
                )));
                self.sync_plan = Some(plan);
            }
            Err(error) => {
                self.status = Some(StatusMessage::error(format!("无法生成同步计划：{error}")));
                self.sync_plan = None;
            }
        }
        cx.notify();
    }

    /// 执行已经确认过的同步计划；覆盖前由 core 层强制备份。
    fn execute_sync_plan(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.sync_plan.clone() else {
            self.status = Some(StatusMessage::warning("请先生成同步计划"));
            cx.notify();
            return;
        };
        let backups = BackupManager::with_default_root();
        self.status = Some(match apply_sync(&plan, self.policy, &backups) {
            Ok(report) => {
                let text = format!(
                    "同步完成：写入 {}，跳过 {}，双份 {}，覆盖前备份 {}",
                    report.written,
                    report.skipped,
                    report.kept_both,
                    report.backups.len()
                );
                if report.skipped > 0 {
                    StatusMessage::warning(text)
                } else {
                    StatusMessage::success(text)
                }
            }
            Err(error) => StatusMessage::error(format!("同步失败：{error}")),
        });
        self.refresh();
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // 播放器管理与配置编辑动作
    // -----------------------------------------------------------------------

    /// 播放器页「查看配置」：重读盘后跳到对应播放器的配置工作区。
    fn open_configs(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.refresh();
        self.config_player = idx.min(self.config_workspaces.len().saturating_sub(1));
        self.config_file = 0;
        self.config_all_files = false;
        self.config_all_lines = false;
        self.config_edit = None;
        let file_count = self
            .config_workspaces
            .get(self.config_player)
            .map(|workspace| workspace.files.len())
            .unwrap_or(0);
        self.status = Some(StatusMessage::info(format!(
            "正在查看 {} 的配置（{} 个文件）",
            self.player_name(self.config_player),
            file_count
        )));
        self.page = Page::Configs;
        cx.notify();
    }

    fn open_player_config_dir(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(dir) = self.config_dir_of(idx) else {
            self.status = Some(StatusMessage::warning("该播放器没有可用的配置目录"));
            cx.notify();
            return;
        };
        self.status = Some(match open_directory(&dir) {
            Ok(()) => StatusMessage::success(format!("已打开 {}", dir.display())),
            Err(error) => StatusMessage::error(error),
        });
        cx.notify();
    }

    fn launch_selected_player(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(exe) = self.players.get(idx).map(|player| player.exe_path.clone()) else {
            return;
        };
        let name = self.player_name(idx);
        self.status = Some(match launch_player(&exe) {
            Ok(()) => StatusMessage::success(format!("已启动 {name}")),
            Err(error) => StatusMessage::error(error),
        });
        cx.notify();
    }

    /// 版本探测要启动子进程，只在用户点击时做一次，不在扫描时批量跑。
    fn probe_version_of(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(exe) = self.players.get(idx).map(|player| player.exe_path.clone()) else {
            return;
        };
        let name = self.player_name(idx);
        self.status = Some(match probe_version(&exe) {
            Some(version) => {
                if let Some(panel) = self.panels.get_mut(idx) {
                    panel.version = Some(version.clone());
                }
                StatusMessage::success(format!("{name}：{version}"))
            }
            None => StatusMessage::warning(format!(
                "{name}：未能读取版本（播放器可能不支持 --version）"
            )),
        });
        cx.notify();
    }

    fn current_config_file(&self) -> Option<(&PlayerConfigWorkspace, &ConfigFileView)> {
        let workspace = self.config_workspaces.get(self.config_player)?;
        let file = workspace.files.get(self.config_file)?;
        Some((workspace, file))
    }

    fn begin_config_edit(
        &mut self,
        player_idx: usize,
        file_idx: usize,
        key: String,
        initial: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = cx.new(|cx| InputState::new(window, cx).default_value(initial));
        self.config_edit = Some(ConfigEdit {
            player_idx,
            file_idx,
            key,
            draft,
        });
        cx.notify();
    }

    fn cancel_config_edit(&mut self, cx: &mut Context<Self>) {
        self.config_edit = None;
        cx.notify();
    }

    fn save_config_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.config_edit.take() else {
            return;
        };
        let value = edit.draft.read(cx).value().to_string();
        // 编辑期间若切了播放器或文件，绝不能把这份草稿写进别的文件。
        if edit.player_idx != self.config_player || edit.file_idx != self.config_file {
            self.status = Some(StatusMessage::warning("编辑期间切换了文件，已取消保存"));
            cx.notify();
            return;
        }
        let target: Option<(PathBuf, ConfigFileFormat)> = self
            .current_config_file()
            .map(|(_, file)| (file.path.clone(), file.format));
        let Some((path, format)) = target else {
            self.status = Some(StatusMessage::error("配置文件已不存在，编辑已取消"));
            cx.notify();
            return;
        };
        let backups = BackupManager::with_default_root();
        let result = document::set_option_value(&path, format, &edit.key, &value, &backups);
        match result {
            Ok(outcome) => {
                let before = outcome.previous.unwrap_or_else(|| "新增".to_string());
                self.status = Some(StatusMessage::success(format!(
                    "{}：{} = {} → {}（已备份 {}）",
                    path.display(),
                    outcome.key,
                    before,
                    outcome.value,
                    outcome.backup_stamp
                )));
                self.refresh();
            }
            Err(error) => self.status = Some(StatusMessage::error(error)),
        }
        cx.notify();
    }

    fn undo_config_edit(&mut self, cx: &mut Context<Self>) {
        let target = self
            .current_config_file()
            .map(|(_, file)| file.path.clone());
        let Some(path) = target else {
            self.status = Some(StatusMessage::warning("当前没有选中的配置文件"));
            cx.notify();
            return;
        };
        let backups = BackupManager::with_default_root();
        self.status = Some(match document::undo_edit_for(&path, &backups) {
            Ok(_) => StatusMessage::success(format!("已撤回 {} 的最近一次编辑", path.display())),
            Err(error) => StatusMessage::error(error),
        });
        self.config_edit = None;
        self.refresh();
        cx.notify();
    }

    /// 配置页的行过滤：只看配置项时隐藏注释与空行；关掉注释时连注释归属一起隐藏。
    fn config_line_visible(&self, line: &ConfigLineView) -> bool {
        let is_entry = matches!(line.kind, ConfigLineKind::Entry | ConfigLineKind::Binding);
        if self.config_entries_only {
            return is_entry;
        }
        if !self.config_show_comments && line.kind == ConfigLineKind::Comment {
            return false;
        }
        true
    }

    // -----------------------------------------------------------------------
    // 标题栏
    // -----------------------------------------------------------------------

    /// 自绘标题栏（窗口选项里隐藏了系统标题栏）。
    ///
    /// 用自绘而非系统标题栏，是为了让标题栏底色跟随昼夜主题——
    /// 系统标题栏在深色应用上仍是白色，构成明显的视觉断层。
    /// 左侧区域承担窗口拖动与双击最大化，右侧是最小化/最大化/关闭。
    fn render_title_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = cx.theme();
        let g = theme::current_glass(cx);
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let hover_bg = t.colors.accent;
        let danger_bg = t.colors.danger;
        let danger_fg = t.colors.primary_foreground;
        let maximize_glyph = if window.is_maximized() { "❐" } else { "▢" };
        let divider = t.colors.border.opacity(0.45);
        let accent_bg = t.colors.accent;

        // 左簇：面板开关 / 搜索 / 筛选 三个图标按钮 + 四个文字菜单。
        // 这是参考软件的窗口左上角结构，保留 Névé 标识在其后。
        let mut left = h_flex().flex_none().items_center().gap_1().pl_2();
        left = left.child(toolbar_icon(
            "tb-sidebar",
            "☰",
            muted,
            hover_bg,
            fg,
            cx.listener(|this, _, _, cx| {
                this.toggle_tab_layout(cx);
            }),
        ));
        left = left.child(toolbar_icon(
            "tb-search",
            "⌕",
            muted,
            hover_bg,
            fg,
            cx.listener(|this, _, _, cx| {
                this.page = Page::Settings;
                this.status = Some(StatusMessage::info("搜索框随设置页一起接入。"));
                cx.notify();
            }),
        ));
        left = left.child(toolbar_icon(
            "tb-filter",
            "▽",
            muted,
            hover_bg,
            fg,
            cx.listener(|this, _, _, cx| this.cycle_policy(cx)),
        ));
        left = left.child(div().w(px(1.)).h(px(16.)).flex_none().bg(divider));
        for menu in TopMenu::ALL {
            let active = self.open_menu == Some(menu);
            let mut item = h_flex()
                .id(ElementId::Name(SharedString::from(format!(
                    "menu-{}",
                    menu.label()
                ))))
                .relative()
                .h(px(24.))
                .px_2()
                .items_center()
                .rounded(px(6.))
                .text_xs()
                .text_color(if active { fg } else { muted })
                .cursor_pointer()
                .when(active, move |this| this.bg(accent_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = if this.open_menu == Some(menu) {
                        None
                    } else {
                        Some(menu)
                    };
                    cx.notify();
                }))
                .child(menu.label());
            if active {
                item = item.child(self.render_menu_popup(menu, window, cx));
            }
            left = left.child(item);
        }

        h_flex()
            .flex_none()
            .h(px(34.))
            .items_center()
            .gap_2()
            // 与侧栏同一层玻璃：常驻容器比卡片更实，靠边框与内容区分层。
            .bg(g.surface_strong)
            .border_b_1()
            .border_color(g.outline)
            .child(left)
            // 拖动区：图标与菜单之后到右侧控件之前，与真实标题栏行为一致。
            .child({
                let drag = h_flex()
                    .id("titlebar-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_2()
                    .pl_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child("Névé"),
                    )
                    .child(div().text_xs().text_color(muted).child("粒雪 · MPV 管理器"));
                // Windows：把这块区域登记成系统标题栏拖动区（WM_NCHITTEST 返回
                // HTCAPTION），拖动、双击最大化、贴边分屏全部由系统接管。
                //
                // 关键坑：这里不能再挂 `on_mouse_down`。gpui 一旦把
                // WM_NCLBUTTONDOWN 判成「已处理」就返回 0，系统收不到拖动消息；
                // 而 `Window::start_window_move()` 在 Windows 平台层是空实现
                // （gpui-pre-windows 没有重写它），所以自己接管必然拖不动。
                #[cfg(windows)]
                let drag = drag.window_control_area(WindowControlArea::Drag);
                // 其他平台没有命中测试通道，只能走 gpui 的窗口移动入口。
                #[cfg(not(windows))]
                let drag = drag
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
                    .on_double_click(|_, window, _| window.zoom_window());
                drag
            })
            .child(
                Button::new("rescan")
                    .label("重新扫描")
                    .primary()
                    .with_size(Size::Small)
                    .on_click(cx.listener(|this, _, _, cx| this.rescan(cx))),
            )
            .child(
                h_flex()
                    .flex_none()
                    .h_full()
                    .items_center()
                    .child(window_control(
                        "win-min",
                        "─",
                        muted,
                        hover_bg,
                        fg,
                        WindowAction::Minimize,
                    ))
                    .child(window_control(
                        "win-max",
                        maximize_glyph,
                        muted,
                        hover_bg,
                        fg,
                        WindowAction::ToggleMaximize,
                    ))
                    .child(window_control(
                        "win-close",
                        "✕",
                        muted,
                        danger_bg,
                        danger_fg,
                        WindowAction::Close,
                    )),
            )
    }

    /// 菜单弹出层。挂在菜单按钮内部（按钮自身 `relative`），
    /// 因此天然对齐到按钮左边缘，不需要手工算偏移。
    fn render_menu_popup(
        &self,
        menu: TopMenu,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = cx.theme();
        let g = theme::current_glass(cx);
        let mut panel = v_flex()
            .absolute()
            .top(px(26.))
            .left(px(0.))
            .w(px(168.))
            .p_1()
            .gap_1()
            .rounded(px(10.))
            // 浮层取玻璃的实体形态：贴在正文上方，不能跟着背景一起变虚。
            .bg(g.overlay)
            .border_1()
            .border_color(g.outline)
            .shadow(vec![BoxShadow {
                color: g.shadow,
                offset: point(px(0.), px(8.)),
                blur_radius: px(20.),
                spread_radius: px(-4.),
                inset: false,
            }])
            .text_color(t.colors.foreground);

        let entry = |label: &'static str, disabled: bool| {
            let fg = if disabled {
                t.colors.muted_foreground
            } else {
                t.colors.foreground
            };
            h_flex()
                .h(px(26.))
                .px_2()
                .items_center()
                .rounded(px(6.))
                .text_xs()
                .text_color(fg)
                .child(label)
        };

        match menu {
            TopMenu::Edit => {
                panel = panel.child(entry("撤销最近一次写入", false));
                panel = panel.child(entry("复制播放器清单", true));
            }
            TopMenu::Window => {
                panel = panel.child(entry("最小化", false));
                panel = panel.child(entry("最大化 / 还原", false));
                panel = panel.child(entry("关闭", false));
            }
            TopMenu::Help => {
                panel = panel.child(entry("界面说明", false));
                panel = panel.child(entry("更新日志", true));
            }
            TopMenu::About => {
                panel = panel.child(entry("Névé 粒雪", false));
                panel = panel.child(entry(env!("CARGO_PKG_VERSION"), true));
            }
        }
        panel
    }

    // -----------------------------------------------------------------------
    // 侧栏
    // -----------------------------------------------------------------------

    /// 顶栏 Tab 布局：主导航变成标题栏下方的横向胶囊条。
    fn render_tab_strip(&self, cx: &mut Context<Self>) -> Div {
        let t = cx.theme();
        let g = theme::current_glass(cx);
        let mut strip = h_flex().gap_1().items_center().px_4().py_2();
        for page in Page::ALL {
            let selected = page == self.page;
            let fg = if selected {
                t.colors.primary_foreground
            } else {
                t.colors.muted_foreground
            };
            let hover = t.colors.secondary;
            let mut tab = h_flex()
                .id(ElementId::Name(SharedString::from(format!(
                    "tab-{}",
                    page.label()
                ))))
                .h(px(26.))
                .px_3()
                .items_center()
                .rounded(px(theme::RADIUS_PILL))
                .text_xs()
                .text_color(fg)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.page = page;
                    cx.notify();
                }))
                .child(page.label());
            if selected {
                tab = tab.bg(t.colors.primary);
            } else {
                tab = tab.hover(move |style| style.bg(hover));
            }
            strip = strip.child(tab);
        }
        strip
            .bg(g.surface_strong)
            .border_b_1()
            .border_color(g.outline)
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> Div {
        let t = cx.theme();
        let mut nav = v_flex().gap_1();
        for page in Page::ALL {
            let selected = page == self.page;
            // 选中项反白：白底黑字（深色）/ 黑底白字（浅色）。
            let fg = if selected {
                t.colors.primary_foreground
            } else {
                t.colors.sidebar_foreground
            };
            let mut item = h_flex()
                .id(ElementId::Name(SharedString::from(format!(
                    "nav-{}",
                    page.label()
                ))))
                .h(px(32.))
                .px_3()
                .gap_2()
                .items_center()
                .rounded(px(theme::RADIUS_PILL))
                .text_sm()
                .text_color(fg)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.page = page;
                    cx.notify();
                }))
                .child(div().text_color(fg).child(page.label()));
            if selected {
                // modern_glass 的选中态是「反白胶囊」，不叠彩色底、不加左侧标记条。
                item = item.bg(t.colors.primary);
            } else {
                // 悬停底色弱于选中底色，避免两者混淆。
                let hover = t.colors.sidebar_accent.opacity(0.55);
                item = item.hover(move |style| style.bg(hover));
            }
            nav = nav.child(item);
        }

        let g = theme::current_glass(cx);
        v_flex()
            .flex_none()
            .w(px(184.))
            .h_full()
            .py_3()
            .px_2()
            .gap_2()
            .bg(g.surface_strong)
            .border_r_1()
            .border_color(g.outline)
            .child(nav)
            .child(div().flex_1())
            .child(
                v_flex()
                    .gap_1()
                    .px_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.colors.muted_foreground)
                            .child(format!("{} 个播放器", self.panels.len())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.colors.muted_foreground)
                            .child(env!("CARGO_PKG_VERSION")),
                    ),
            )
    }

    // -----------------------------------------------------------------------
    // 内容区：页头
    // -----------------------------------------------------------------------

    fn render_page_header(&self, cx: &mut Context<Self>) -> Div {
        let t = cx.theme();
        let mut head = v_flex().gap_1().px_6().pt_5().pb_4();

        let mut title_row = h_flex().items_center().gap_3().child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.colors.foreground)
                .child(self.page.label()),
        );
        // 说明文字直接落在窗口底色上，而底色是半透的——后面是深色壁纸时它会降到中灰，
        // 次级灰字（实测 2.7:1）根本压不住，所以这里用主色，靠字号和字重区分层级。
        title_row = title_row.child(
            div()
                .text_xs()
                .text_color(t.colors.foreground)
                .child(self.page.description()),
        );
        head = head.child(title_row);

        // 工具行：只在有写入动作的页面出现；冲突策略与同步绑定，配置页不需要它，
        // 但编辑/撤回的结果提示必须能看到。
        if matches!(
            self.page,
            Page::Overview
                | Page::Players
                | Page::Scripts
                | Page::Filters
                | Page::Skins
                | Page::Configs
                | Page::Backup
        ) {
            let mut tools = h_flex().items_center().gap_2().pt_2();
            if matches!(self.page, Page::Overview | Page::Players) {
                tools = tools.child(
                    Button::new("policy")
                        .label(self.policy_label())
                        .with_size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.cycle_policy(cx))),
                );
            }
            if let Some(status) = &self.status {
                let color = status.kind.color(cx);
                tools = tools.child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(div().text_xs().text_color(color).child(status.kind.glyph()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(color)
                                .child(status.text.clone()),
                        ),
                );
            }
            head = head.child(tools);
        }

        head.border_b_1()
            .border_color(theme::current_glass(cx).highlight)
    }

    // -----------------------------------------------------------------------
    // 概览页
    // -----------------------------------------------------------------------

    fn render_overview(&self, cx: &mut Context<Self>) -> AnyElement {
        let installed = self.panels.iter().filter(|p| p.uosc.installed).count();
        let scripts: usize = self.panels.iter().map(|p| p.scripts.len()).sum();
        let issues: usize = self.panels.iter().map(PlayerPanel::issue_count).sum();

        let mut body = v_flex().gap_4();

        body = body.child(
            h_flex()
                .gap_3()
                .child(stat_card(
                    self.panels.len().to_string(),
                    "检测到的播放器",
                    "使用 MPV 内核".to_string(),
                    cx,
                ))
                .child(stat_card(
                    installed.to_string(),
                    "已安装 uosc",
                    format!("共 {} 个可管理", self.panels.len()),
                    cx,
                ))
                .child(stat_card(
                    scripts.to_string(),
                    "已安装脚本",
                    "含目录型脚本".to_string(),
                    cx,
                ))
                .child(stat_card(
                    issues.to_string(),
                    "待处理事项",
                    "依赖缺失与配置冲突".to_string(),
                    cx,
                )),
        );

        // 待处理事项清单：把「需要处理」变成可点击入口。
        let mut findings = card(cx);
        findings = findings.child(section_title("待处理事项", cx));
        if self.panels.is_empty() {
            findings = findings.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child("未检测到播放器，先安装 mpv、mpv.net 或整合包后重新扫描。"),
            );
        } else {
            let mut rows = 0_usize;
            for (idx, panel) in self.panels.iter().enumerate() {
                if panel.issue_count() == 0 && panel.uosc.installed {
                    continue;
                }
                rows += 1;
                let hint = if panel.config_dir.is_none() {
                    "未找到配置目录".to_string()
                } else if !panel.uosc.installed {
                    "uosc 未安装".to_string()
                } else {
                    format!("{} 项问题", panel.issue_count())
                };
                findings = findings.child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(160.))
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().colors.foreground)
                                .child(panel.name.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(cx.theme().colors.warning)
                                .child(hint),
                        )
                        .child(
                            Button::new(SharedString::from(format!("go-{idx}")))
                                .label("查看")
                                .with_size(Size::XSmall)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.page = Page::Players;
                                    cx.notify();
                                })),
                        ),
                );
            }
            if rows == 0 {
                findings = findings.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.success)
                        .child("✓ 全部播放器状态正常"),
                );
            }
        }
        body = body.child(findings);

        // 最近操作
        let mut recent = card(cx);
        recent = recent.child(section_title("最近操作", cx));
        recent = recent.child(match &self.status {
            Some(status) => h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(status.kind.color(cx))
                        .child(status.kind.glyph()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(cx.theme().colors.foreground)
                        .child(status.text.clone()),
                ),
            None => div()
                .text_xs()
                .text_color(cx.theme().colors.muted_foreground)
                .child("本次会话还没有执行写入操作。所有写入前会自动备份。"),
        });
        body = body.child(recent);

        body.into_any_element()
    }

    // -----------------------------------------------------------------------
    // 播放器页
    // -----------------------------------------------------------------------

    fn render_players(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.panels.is_empty() {
            let action = Button::new("rescan-empty")
                .label("重新扫描")
                .primary()
                .with_size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)))
                .into_any_element();
            return empty_state(
                "未检测到 MPV 内核播放器",
                "已扫描常见安装路径、注册表卸载项与 PATH。安装播放器或整合包后重新扫描。",
                Some(action),
                cx,
            )
            .into_any_element();
        }

        let mut body = v_flex().gap_3();
        for idx in 0..self.panels.len() {
            body = body.child(self.render_player_card(idx, cx));
        }
        body.into_any_element()
    }

    fn render_player_card(&self, idx: usize, cx: &mut Context<Self>) -> AnyElement {
        let panel = self.panels[idx].clone();
        let t = cx.theme();
        let mut body = card(cx);

        // --- 头部：名称 + 类型 + 便携 + 版本 | 主要操作 ---
        let mut title_row = h_flex().items_center().gap_2().child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.colors.foreground)
                .child(panel.name.clone()),
        );
        // 类型与名称同名时不重复显示，避免出现「mpv mpv」。
        if !panel.kind_label.eq_ignore_ascii_case(&panel.name) {
            title_row = title_row.child(badge(
                panel.kind_label.clone(),
                t.colors.primary,
                t.colors.secondary,
            ));
        }
        if panel.portable {
            title_row = title_row.child(badge(
                "便携版",
                t.colors.muted_foreground,
                t.colors.secondary,
            ));
        }
        title_row = title_row.child(badge(
            panel
                .version
                .clone()
                .unwrap_or_else(|| "版本未知".to_string()),
            t.colors.muted_foreground,
            t.colors.secondary,
        ));

        let info = v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(title_row)
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(t.colors.muted_foreground)
                    .child(panel.exe_path.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(t.colors.muted_foreground)
                    .child(format!("配置目录 {}", panel.config_dir_label)),
            );

        let mut actions = h_flex().flex_none().items_center().gap_2();
        if panel.config_dir.is_some() {
            if panel.uosc.installed {
                actions = actions
                    .child(
                        Button::new(SharedString::from(format!("update-{idx}")))
                            .label("更新 uosc")
                            .with_size(Size::Small)
                            .on_click(cx.listener(move |this, _, _, cx| this.update(idx, cx))),
                    )
                    .child(
                        Button::new(SharedString::from(format!("undo-{idx}")))
                            .label(format!("撤回配置（{}）", panel.undo_available))
                            .with_size(Size::Small)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.undo_uosc_conf(idx, cx)),
                            ),
                    );
            } else {
                actions = actions.child(
                    Button::new(SharedString::from(format!("install-{idx}")))
                        .label("安装 uosc")
                        .primary()
                        .with_size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| this.install(idx, cx))),
                );
            }
        }

        let mut head = h_flex().items_start().gap_3().child(info);
        head = head.child(actions);
        body = body.child(head);

        // --- 状态摘要：一屏可扫读，问题优先 ---
        let conflict_count =
            panel.report.input_conflicts.len() + panel.report.value_conflicts.len();
        let mut summary = h_flex().flex_wrap().items_center().gap_2();
        if panel.config_dir.is_none() {
            summary = summary.child(badge("无配置目录", t.colors.warning, t.colors.secondary));
        } else if panel.uosc.installed {
            summary = summary.child(badge("uosc 已安装", t.colors.success, t.colors.secondary));
        } else {
            summary = summary.child(badge("uosc 未安装", t.colors.warning, t.colors.secondary));
        }
        summary = summary.child(badge(
            format!("脚本 {}", panel.scripts.len()),
            t.colors.muted_foreground,
            t.colors.secondary,
        ));
        if panel.deps.is_empty() {
            summary = summary.child(badge("依赖完整", t.colors.success, t.colors.secondary));
        } else {
            summary = summary.child(badge(
                format!("依赖缺失 {}", panel.deps.len()),
                t.colors.warning,
                t.colors.secondary,
            ));
        }
        if panel.config_dir.is_some() {
            if !panel.report.has_findings() {
                summary = summary.child(badge("配置正常", t.colors.success, t.colors.secondary));
            } else {
                summary = summary.child(badge(
                    format!("配置问题 {}", conflict_count + panel.report.warnings.len()),
                    t.colors.warning,
                    t.colors.secondary,
                ));
            }
        }
        if panel.undo_available > 0 {
            summary = summary.child(badge(
                format!("可撤回 {}", panel.undo_available),
                t.colors.muted_foreground,
                t.colors.secondary,
            ));
        }
        body = body.child(summary);

        // --- 管理动作：配置查看、目录、启动、惰性版本探测 ---
        let mut manage = h_flex().flex_wrap().items_center().gap_2();
        manage = manage.child(
            Button::new(SharedString::from(format!("open-configs-{idx}")))
                .label("查看配置")
                .with_size(Size::XSmall)
                .on_click(cx.listener(move |this, _, _, cx| this.open_configs(idx, cx))),
        );
        if panel.config_dir.is_some() {
            manage = manage.child(
                Button::new(SharedString::from(format!("open-dir-{idx}")))
                    .label("打开配置目录")
                    .with_size(Size::XSmall)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.open_player_config_dir(idx, cx)),
                    ),
            );
        }
        manage = manage.child(
            Button::new(SharedString::from(format!("launch-{idx}")))
                .label("启动播放器")
                .with_size(Size::XSmall)
                .on_click(cx.listener(move |this, _, _, cx| this.launch_selected_player(idx, cx))),
        );
        manage = manage.child(
            Button::new(SharedString::from(format!("version-{idx}")))
                .label("探测版本")
                .with_size(Size::XSmall)
                .on_click(cx.listener(move |this, _, _, cx| this.probe_version_of(idx, cx))),
        );
        body = body.child(manage);

        // --- uosc.conf 取值：按分类分组，chip 流呈现 ---
        if let Some(options) = &panel.options {
            let mut groups: Vec<(&'static str, Vec<&UoscOptionValue>)> = Vec::new();
            for option in options {
                match groups
                    .iter_mut()
                    .find(|(name, _)| *name == option.spec.category)
                {
                    Some((_, list)) => list.push(option),
                    None => groups.push((option.spec.category, vec![option])),
                }
            }
            let mut rows = v_flex().gap_2();
            for (category, list) in groups {
                let mut chips = h_flex().flex_wrap().items_center().gap_4();
                for option in list {
                    // 空字符串与未设置都按「默认」呈现，避免出现 `key =` 这种悬空等号。
                    let value = option
                        .current
                        .clone()
                        .filter(|v| !v.trim().is_empty())
                        .unwrap_or_else(|| "默认".to_string());
                    chips = chips.child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.colors.muted_foreground)
                                    .child(option.spec.label),
                            )
                            // 等号弱化到几乎不可见：它只是提示「这是个 conf 键值」，
                            // 不该与键名、取值争夺注意力。
                            .child(
                                div()
                                    .text_xs()
                                    .opacity(0.45)
                                    .text_color(t.colors.muted_foreground)
                                    .child("="),
                            )
                            // 取值放进淡色底片，键与值在视觉上成组，长行也便于定位。
                            .child(badge(value, t.colors.foreground, t.colors.secondary)),
                    );
                }
                rows = rows.child(
                    h_flex()
                        .items_start()
                        .gap_3()
                        .child(
                            div()
                                .w(px(64.))
                                .flex_none()
                                .text_xs()
                                .text_color(t.colors.muted_foreground)
                                .child(category),
                        )
                        .child(div().flex_1().min_w_0().child(chips)),
                );
            }
            body = body.child(section_divider(cx));
            body = body.child(
                v_flex()
                    .gap_2()
                    .child(section_title("uosc.conf 取值", cx))
                    .child(rows),
            );
        }

        // --- 脚本列表（含启停开关）---
        if !panel.scripts.is_empty() {
            // 整合包常见 30+ 脚本，全量展开会让单卡高度失控；默认只列前几条。
            const SCRIPT_PREVIEW: usize = 6;
            let expanded = self.expanded_scripts.contains(&idx);
            let shown = if expanded {
                panel.scripts.len()
            } else {
                panel.scripts.len().min(SCRIPT_PREVIEW)
            };
            let mut rows = v_flex().gap_1();
            for (script_idx, script) in panel.scripts.iter().take(shown).enumerate() {
                let enabled = script.enabled;
                // 名称列与 conf 列定宽，开关紧跟在 conf 列之后，多行之间纵向对齐便于扫读。
                // 不插 flex_1 撑开：否则开关会被推到卡片最右侧，中间留出一大片空白。
                let mut row = h_flex()
                    .h(px(26.))
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(196.))
                            .flex_none()
                            .truncate()
                            .text_xs()
                            .text_color(if enabled {
                                t.colors.foreground
                            } else {
                                t.colors.muted_foreground
                            })
                            .child(script.name.clone()),
                    )
                    .child(
                        div()
                            .w(px(60.))
                            .flex_none()
                            .when(script.has_script_opt, |cell| {
                                cell.child(badge(
                                    "有 conf",
                                    t.colors.muted_foreground,
                                    t.colors.secondary,
                                ))
                            }),
                    );
                row = row.child(
                    Switch::new(SharedString::from(format!("sw-{idx}-{script_idx}")))
                        .checked(enabled)
                        .with_size(Size::Small)
                        .on_click(cx.listener(move |this, _checked, _, cx| {
                            this.toggle_script(idx, script_idx, cx)
                        })),
                );
                rows = rows.child(row);
            }
            let mut section = v_flex()
                .gap_2()
                .child(section_title("脚本", cx))
                .child(rows);
            if panel.scripts.len() > SCRIPT_PREVIEW {
                let label = if expanded {
                    "收起".to_string()
                } else {
                    format!("展开全部 {}", panel.scripts.len())
                };
                // 包一层 h_flex，避免按钮在纵向容器里被拉满整行宽度。
                section = section.child(
                    h_flex().child(
                        Button::new(SharedString::from(format!("expand-{idx}")))
                            .label(label)
                            .with_size(Size::XSmall)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_scripts_expanded(idx, cx)
                            })),
                    ),
                );
            }
            body = body.child(section_divider(cx));
            body = body.child(section);
        }

        // --- 依赖 ---
        if !panel.deps.is_empty() {
            let mut rows = v_flex().gap_1();
            for issue in &panel.deps {
                rows = rows.child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(div().text_xs().text_color(t.colors.warning).child("!"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(t.colors.warning)
                                .child(format!(
                                    "{} 缺少依赖：{}",
                                    issue.script,
                                    issue.missing.join("、")
                                )),
                        ),
                );
            }
            body = body.child(section_divider(cx));
            body = body.child(
                v_flex()
                    .gap_2()
                    .child(section_title("依赖检查", cx))
                    .child(rows),
            );
        }

        // --- 配置冲突 ---
        let has_conflict_detail = conflict_count > 0
            || !panel.report.warnings.is_empty()
            || panel.options_warning.is_some();
        if has_conflict_detail {
            let mut rows = v_flex().gap_1();
            for conflict in &panel.report.input_conflicts {
                let effective = &conflict.bindings[conflict.effective_index];
                rows = rows.child(div().text_xs().text_color(t.colors.warning).child(format!(
                    "按键 {}：{} 处绑定，生效「{}」（{}，行 {}）",
                    conflict.key,
                    conflict.bindings.len(),
                    effective.command,
                    effective.source,
                    effective.line_no
                )));
            }
            for conflict in &panel.report.value_conflicts {
                rows = rows.child(div().text_xs().text_color(t.colors.warning).child(format!(
                    "配置 {}：{} 处定义，生效「{}」",
                    conflict.key,
                    conflict.values.len(),
                    conflict.effective
                )));
            }
            for warning in &panel.report.warnings {
                rows = rows.child(
                    div()
                        .text_xs()
                        .text_color(t.colors.warning)
                        .child(format!("! {warning}")),
                );
            }
            if let Some(warning) = &panel.options_warning {
                rows = rows.child(
                    div()
                        .text_xs()
                        .text_color(t.colors.warning)
                        .child(format!("! {warning}")),
                );
            }
            body = body.child(section_divider(cx));
            body = body.child(
                v_flex()
                    .gap_2()
                    .child(section_title("配置检查", cx))
                    .child(rows),
            );
        }

        // --- 跨包同步 ---
        let targets: Vec<(usize, String)> = self
            .panels
            .iter()
            .enumerate()
            .filter(|(dst_idx, dst)| *dst_idx != idx && dst.config_dir.is_some())
            .map(|(dst_idx, dst)| (dst_idx, dst.name.clone()))
            .collect();
        if !panel.scripts.is_empty() && !targets.is_empty() {
            let mut rows = v_flex().gap_2();
            for script in &panel.scripts {
                let mut row = h_flex().items_center().gap_2().child(
                    div()
                        .w(px(120.))
                        .flex_none()
                        .truncate()
                        .text_xs()
                        .text_color(t.colors.foreground)
                        .child(script.name.clone()),
                );
                for (dst_idx, dst_name) in &targets {
                    let script_name = script.name.clone();
                    let dst_idx = *dst_idx;
                    row = row.child(
                        Button::new(SharedString::from(format!(
                            "sync-{idx}-{dst_idx}-{}",
                            script.name
                        )))
                        .label(dst_name.clone())
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.sync_script(idx, &script_name, dst_idx, cx)
                        })),
                    );
                }
                rows = rows.child(row);
            }
            body = body.child(section_divider(cx));
            body = body.child(
                v_flex()
                    .gap_2()
                    .child(section_title("同步到其他播放器", cx))
                    .child(rows),
            );
        }

        body.into_any_element()
    }

    // -----------------------------------------------------------------------
    // 配置页：原文逐行 + 注释 + 生效关系 + 冲突 + 值级编辑
    // -----------------------------------------------------------------------

    /// 配置页。数据全部来自 `core::config::document` 的逐行视图，
    /// 这里不读文件字节，也不自己拼 conf 文本。
    fn render_configs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.clamp_config_selection();
        let t = cx.theme();
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let primary = t.colors.primary;
        let primary_fg = t.colors.primary_foreground;
        let secondary = t.colors.secondary;
        let success = t.colors.success;
        let warning = t.colors.warning;

        if self.config_workspaces.is_empty() {
            let action = Button::new("configs-rescan-empty")
                .label("重新扫描")
                .primary()
                .with_size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)))
                .into_any_element();
            return empty_state(
                "未检测到 MPV 内核播放器",
                "配置页按播放器分组展示 mpv.conf、input.conf 与脚本选项。安装播放器后重新扫描。",
                Some(action),
                cx,
            )
            .into_any_element();
        }

        let mut body = v_flex().gap_4();

        // --- 播放器选择 ---
        let mut player_row = h_flex().flex_wrap().items_center().gap_2();
        for (idx, workspace) in self.config_workspaces.iter().enumerate() {
            let selected = idx == self.config_player;
            let mut button = Button::new(SharedString::from(format!("cfg-player-{idx}")))
                .label(format!(
                    "{}（{} 文件）",
                    workspace.player_name,
                    workspace.files.len()
                ))
                .with_size(Size::XSmall);
            if selected {
                button = button.primary();
            }
            player_row = player_row.child(button.on_click(cx.listener(move |this, _, _, cx| {
                this.config_player = idx;
                this.config_file = 0;
                this.config_all_files = false;
                this.config_all_lines = false;
                this.config_edit = None;
                cx.notify();
            })));
        }
        body = body.child(
            card(cx)
                .gap_2()
                .child(section_title("选择播放器", cx))
                .child(player_row),
        );

        // --- 文件选择 ---
        let workspace = &self.config_workspaces[self.config_player];
        let file_count = workspace.files.len();
        let shown_files = if self.config_all_files {
            file_count
        } else {
            file_count.min(12)
        };
        let mut file_row = h_flex().flex_wrap().gap_2();
        for (idx, file) in workspace.files.iter().take(shown_files).enumerate() {
            let selected = idx == self.config_file;
            file_row = file_row.child(
                h_flex()
                    .id(ElementId::Name(SharedString::from(format!(
                        "cfg-file-{idx}"
                    ))))
                    .h(px(24.))
                    .px_2()
                    .items_center()
                    .rounded(px(6.))
                    .text_xs()
                    .bg(if selected { primary } else { secondary })
                    .text_color(if selected { primary_fg } else { fg })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.config_file = idx;
                        this.config_all_lines = false;
                        this.config_edit = None;
                        cx.notify();
                    }))
                    .child(file.name.clone()),
            );
        }
        if file_count > shown_files {
            file_row = file_row.child(
                Button::new("cfg-more-files")
                    .label(format!("展开全部 {file_count}"))
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.config_all_files = !this.config_all_files;
                        cx.notify();
                    })),
            );
        }
        if file_count == 0 {
            file_row = file_row.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("该配置目录里还没有 .conf 文件"),
            );
        }
        let mut file_card = card(cx)
            .gap_2()
            .child(section_title("配置文件", cx))
            .child(file_row);
        let mut location = format!(
            "配置目录 {}",
            workspace
                .config_dir
                .as_ref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "未找到".to_string())
        );
        if let Some(file) = workspace.files.get(self.config_file) {
            location.push_str(&format!(" · 当前格式 {}", file.format.label()));
        }
        file_card = file_card.child(div().text_xs().text_color(muted).child(location));
        body = body.child(file_card);

        // 当前文件从工作区里克隆一份：后面要同时读 self 的状态与 cx 的监听器，
        // 持有跨调用的引用会把借用缠在一起；单个文件的克隆开销可以忽略。
        let current = self
            .current_config_file()
            .map(|(workspace, file)| (workspace.config_dir.clone(), file.clone()));
        let Some((config_dir, file)) = current else {
            return body
                .child(
                    card(cx).child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("先创建 mpv.conf 或 input.conf，再回来查看；也可以点「打开配置目录」在外部编辑器里新建。"),
                    ),
                )
                .into_any_element();
        };

        // --- 统计 + 过滤 + 动作 ---
        let backups = BackupManager::with_default_root();
        let undo_count = document::available_undo(&file.path, &backups);
        let mut stats = h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(badge(format!("{} 行", file.lines.len()), fg, secondary))
            .child(badge(format!("{} 配置项", file.entry_count), fg, secondary))
            .child(badge(
                format!("{} 注释", file.comment_count + file.inline_comment_count),
                primary,
                secondary,
            ))
            .child(badge(
                format!("{} 生效", file.effective_count),
                success,
                secondary,
            ));
        if file.superseded_count > 0 {
            stats = stats.child(badge(
                format!("{} 被覆盖", file.superseded_count),
                warning,
                secondary,
            ));
        }
        stats = stats
            .child(badge(file.line_ending.label(), muted, secondary))
            .child(badge(
                if file.round_trip {
                    "往返 ✓"
                } else {
                    "往返 ✗"
                },
                if file.round_trip { success } else { warning },
                secondary,
            ));

        let show_comments = self.config_show_comments;
        let entries_only = self.config_entries_only;
        let mut tools = h_flex().flex_wrap().items_center().gap_2();
        tools = tools
            .child(
                h_flex()
                    .id(ElementId::Name(SharedString::from("cfg-toggle-comments")))
                    .h(px(24.))
                    .px_2()
                    .items_center()
                    .rounded(px(6.))
                    .text_xs()
                    .bg(if show_comments { primary } else { secondary })
                    .text_color(if show_comments { primary_fg } else { fg })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.config_show_comments = !this.config_show_comments;
                        cx.notify();
                    }))
                    .child(if show_comments {
                        "✓ 显示注释"
                    } else {
                        "隐藏注释"
                    }),
            )
            .child(
                h_flex()
                    .id(ElementId::Name(SharedString::from("cfg-toggle-entries")))
                    .h(px(24.))
                    .px_2()
                    .items_center()
                    .rounded(px(6.))
                    .text_xs()
                    .bg(if entries_only { primary } else { secondary })
                    .text_color(if entries_only { primary_fg } else { fg })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.config_entries_only = !this.config_entries_only;
                        cx.notify();
                    }))
                    .child(if entries_only {
                        "✓ 只看配置项"
                    } else {
                        "显示全文"
                    }),
            )
            .child(
                Button::new("cfg-rescan")
                    .label("重新扫描")
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh();
                        this.status = Some(StatusMessage::info("配置已重新读取"));
                        cx.notify();
                    })),
            );
        if let Some(dir) = &config_dir {
            let path = dir.clone();
            tools = tools.child(
                Button::new("cfg-open-dir")
                    .label("打开配置目录")
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.status = Some(match open_directory(&path) {
                            Ok(()) => StatusMessage::success(format!("已打开 {}", path.display())),
                            Err(error) => StatusMessage::error(error),
                        });
                        cx.notify();
                    })),
            );
        }
        if undo_count > 0 {
            tools = tools.child(
                Button::new("cfg-undo")
                    .label(format!("撤回编辑（{undo_count}）"))
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(|this, _, _, cx| this.undo_config_edit(cx))),
            );
        }
        body = body.child(
            card(cx)
                .gap_2()
                .child(section_title(
                    format!("{} · {}", file.name, file.summary()),
                    cx,
                ))
                .child(stats)
                .child(tools),
        );

        // --- 编辑条 ---
        if let Some(edit) = self.config_edit.clone() {
            let draft = edit.draft.clone();
            let edit_row = h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(fg)
                        .child(format!("编辑 {} =", edit.key)),
                )
                .child(div().w(px(220.)).child(Input::new(&draft).small()))
                .child(
                    Button::new("cfg-save")
                        .label("保存")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| this.save_config_edit(cx))),
                )
                .child(
                    Button::new("cfg-cancel")
                        .label("取消")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_config_edit(cx))),
                );
            body = body.child(
                card(cx).gap_2().child(edit_row).child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("只改生效行；注释、缩进与行尾说明原样保留，写前自动备份。"),
                ),
            );
        }

        // --- 原文逐行 ---
        let mut line_list = v_flex().gap_0();
        let mut shown_lines = 0_usize;
        let mut hidden_lines = 0_usize;
        const LINE_LIMIT: usize = 240;
        for line in &file.lines {
            if !self.config_line_visible(line) {
                continue;
            }
            if !self.config_all_lines && shown_lines >= LINE_LIMIT {
                hidden_lines += 1;
                continue;
            }
            shown_lines += 1;
            line_list = line_list.child(self.render_config_line(
                line,
                &file,
                self.config_player,
                self.config_file,
                cx,
            ));
        }
        if shown_lines == 0 {
            line_list = line_list.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("当前过滤条件下没有可显示的行。"),
            );
        }
        let mut line_card = card(cx).gap_1().child(line_list);
        if let Some(error) = &file.error {
            line_card = line_card.child(
                div()
                    .text_xs()
                    .text_color(warning)
                    .child(format!("! {error}")),
            );
        } else if !file.round_trip {
            line_card = line_card.child(
                div()
                    .text_xs()
                    .text_color(warning)
                    .child("! 往返自检未通过（可能是混合行尾），为避免破坏原文已禁用编辑。"),
            );
        }
        if hidden_lines > 0 || self.config_all_lines && file.lines.len() > LINE_LIMIT {
            line_card = line_card.child(
                Button::new("cfg-more-lines")
                    .label(if self.config_all_lines {
                        "收起长文件".to_string()
                    } else {
                        format!("继续显示剩余 {hidden_lines} 行")
                    })
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.config_all_lines = !this.config_all_lines;
                        cx.notify();
                    })),
            );
        }
        body = body.child(line_card);

        // --- 冲突与警告：生效值 + 来源文件 + 行号 ---
        let report = self
            .panels
            .get(self.config_player)
            .map(|panel| panel.report.clone())
            .unwrap_or_default();
        if report.has_findings() {
            let mut rows = v_flex().gap_1();
            for conflict in &report.value_conflicts {
                if let Some(last) = conflict.values.last() {
                    rows = rows.child(div().text_xs().text_color(warning).child(format!(
                        "{}：生效「{}」· {} 第 {} 行 · 共 {} 处定义",
                        conflict.key,
                        conflict.effective,
                        last.source,
                        last.line_no + 1,
                        conflict.values.len()
                    )));
                }
            }
            for conflict in &report.input_conflicts {
                if let Some(effective) = conflict.bindings.get(conflict.effective_index) {
                    rows = rows.child(div().text_xs().text_color(warning).child(format!(
                        "按键 {}：生效「{}」· {} 第 {} 行 · 共 {} 处绑定",
                        conflict.key,
                        effective.command,
                        effective.source,
                        effective.line_no + 1,
                        conflict.bindings.len()
                    )));
                }
            }
            for text in &report.warnings {
                rows = rows.child(
                    div()
                        .text_xs()
                        .text_color(warning)
                        .child(format!("! {text}")),
                );
            }
            body = body.child(
                card(cx)
                    .gap_2()
                    .child(section_title("冲突与警告（生效值 + 来源 + 行号）", cx))
                    .child(rows),
            );
        }

        body.child(
            card(cx).child(
                div()
                    .text_xs()
                    .text_color(fg)
                    .child("注释分两类：整行 # 说明与行尾 # 说明。mpv 官方语法不识别行尾注释（会把它算进取值），这里只在展示层拆开标注；编辑时整行原文写回，不改变语义。"),
            ),
        )
        .into_any_element()
    }

    /// 一行原文：行号 + 类型 + 主文本/行尾注释 + 生效状态 + 编辑入口 + 注释归属。
    fn render_config_line(
        &self,
        line: &ConfigLineView,
        file: &ConfigFileView,
        player_idx: usize,
        file_idx: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = cx.theme();
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let primary = t.colors.primary;
        let secondary = t.colors.secondary;
        let success = t.colors.success;
        let warning = t.colors.warning;

        let is_comment = line.kind == ConfigLineKind::Comment;
        let is_content = matches!(line.kind, ConfigLineKind::Entry | ConfigLineKind::Binding);
        let kind_color = if is_comment {
            primary
        } else if is_content {
            fg
        } else {
            muted
        };
        let text_color = if is_content
            || matches!(
                line.kind,
                ConfigLineKind::Verbatim | ConfigLineKind::Section
            ) {
            fg
        } else {
            muted
        };

        let mut text_row = h_flex().flex_1().min_w_0().items_center();
        if is_comment {
            text_row = text_row
                .pl(px((line.indent as f32).min(16.)))
                .child(div().text_xs().text_color(primary).child("│ "));
        }
        text_row = text_row.child(
            div()
                .text_xs()
                .truncate()
                .text_color(text_color)
                .child(line.text.clone()),
        );
        if self.config_show_comments
            && let Some(note) = &line.inline_comment
        {
            text_row = text_row.child(
                div()
                    .text_xs()
                    .flex_none()
                    .text_color(muted)
                    .child(format!("  {note}")),
            );
        }

        let mut row = h_flex()
            .items_center()
            .gap_2()
            .py_1()
            .child(
                div()
                    .w(px(34.))
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child(line.display_line_no().to_string()),
            )
            .child(
                div()
                    .w(px(48.))
                    .flex_none()
                    .text_xs()
                    .text_color(kind_color)
                    .child(line.kind.label()),
            )
            .child(text_row);

        row = match line.effective {
            EffectiveState::Active => row.child(badge("生效", success, secondary)),
            EffectiveState::Superseded(by) => {
                row.child(badge(format!("被第 {} 行覆盖", by + 1), warning, secondary))
            }
            EffectiveState::NotApplicable => row,
        };

        if file.editable()
            && line.effective == EffectiveState::Active
            && is_content
            && let Some(key) = line.key.clone()
        {
            let initial = line.value.clone().unwrap_or_default();
            row = row.child(
                Button::new(SharedString::from(format!(
                    "cfg-edit-{file_idx}-{}",
                    line.line_no
                )))
                .label("编辑")
                .with_size(Size::XSmall)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.begin_config_edit(
                        player_idx,
                        file_idx,
                        key.clone(),
                        initial.clone(),
                        window,
                        cx,
                    );
                })),
            );
        }

        let mut cell = v_flex().gap_0().child(row);
        if self.config_show_comments
            && let Some(note) = &line.doc_comment
        {
            cell = cell.child(
                div()
                    .pl(px(90.))
                    .text_xs()
                    .truncate()
                    .text_color(muted)
                    .child(format!("说明：{note}")),
            );
        }
        cell.into_any_element()
    }

    // -----------------------------------------------------------------------
    // 未接入页面
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // 设置页（外观）
    // -----------------------------------------------------------------------

    /// 百分比行：减号 + 可拖拽滑杆 + 加号 + 数值。
    ///
    /// 轨道用组件库的 `Slider`：**必须**由它自己记录渲染后的 bounds 才能把指针位置换算成值，
    /// 自己画一条轨道拿不到 bounds（GPUI 的 `Div` 不暴露自己的几何），也就无从做绝对定位。
    /// 步进 1、范围 0..100，即 1% 精度；拖到元素外仍跟手，松手（含在窗口外松手）才落盘。
    /// 加减按钮保留为 1% 微调，步进与滑杆一致。
    fn percent_control(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        value: u8,
        state: &Entity<SliderState>,
        set: fn(&mut Appearance, u8),
    ) -> AnyElement {
        let t = cx.theme();
        let muted = t.colors.muted_foreground;
        let fill_color = t.colors.primary;
        let fg = t.colors.foreground;
        let hover = t.colors.secondary;
        const TRACK: f32 = 180.;

        let minus = h_flex()
            .id(ElementId::Name(SharedString::from(format!("{id}-minus"))))
            .w(px(26.))
            .h(px(24.))
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .text_sm()
            .text_color(muted)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                let next = value.saturating_sub(1);
                this.update_appearance(window, cx, |appearance| set(appearance, next));
            }))
            .child("−");
        let plus = h_flex()
            .id(ElementId::Name(SharedString::from(format!("{id}-plus"))))
            .w(px(26.))
            .h(px(24.))
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .text_sm()
            .text_color(muted)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                let next = (value + 1).min(100);
                this.update_appearance(window, cx, |appearance| set(appearance, next));
            }))
            .child("+");

        h_flex()
            .items_center()
            .gap_3()
            .child(minus)
            .child(
                Slider::new(state)
                    // 轨道色与填充色都取 `background`（`text_color` 是滑块本体的色）。
                    .w(px(TRACK))
                    .flex_none()
                    .bg(fill_color)
                    .text_color(fg),
            )
            .child(plus)
            .child(
                div()
                    .w(px(38.))
                    .text_xs()
                    .text_color(fg)
                    .child(format!("{value}%")),
            )
            .into_any_element()
    }

    /// 主题色板。
    fn accent_swatches(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let ring = t.colors.foreground;
        let current = self.appearance.accent;
        let mut row = h_flex().items_center().gap_2();
        for accent in Accent::ALL {
            let selected = accent == current;
            let color = theme::color(accent.swatch());
            let mut dot = h_flex()
                .id(ElementId::Name(SharedString::from(format!(
                    "accent-{}",
                    accent.label()
                ))))
                .w(px(22.))
                .h(px(22.))
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(color)
                .cursor_pointer()
                .when(selected, move |this| this.border_2().border_color(ring))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.update_appearance(window, cx, |appearance| appearance.accent = accent);
                }));
            if selected {
                dot = dot.child(div().text_xs().text_color(theme::color(0x000000)).child(""));
            }
            row = row.child(dot);
        }
        row.into_any_element()
    }

    /// 自定义背景图：铺在渐变之下，占满整窗。
    ///
    /// 图片缺失或解码失败时 `img` 什么都不画，窗口仍由系统合成兜底，不会整块变黑。
    fn background_layer(&self, g: theme::Glass) -> Option<AnyElement> {
        let path = self.appearance.background_image.trim();
        if self.appearance.material != Material::CustomImage || path.is_empty() {
            return None;
        }
        let source = ImageSource::Resource(Resource::Path(Arc::from(Path::new(path))));
        Some(
            div()
                .absolute()
                .inset_0()
                .child(
                    img(source)
                        .w_full()
                        .h_full()
                        .object_fit(ObjectFit::Cover)
                        .opacity(g.background_alpha),
                )
                .into_any_element(),
        )
    }

    /// 选一张图片做窗口背景。系统文件对话框异步返回，结果回到主线程再落盘。
    fn choose_background_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择窗口背景图片".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            // 外层 `Result` 是通道本身被取消，内层才是文件对话框的结果。
            let Ok(Ok(Some(paths))) = prompt.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            // 对话框可能被取消，也可能实体已释放；这两种情况都不值得打断界面。
            let _ = this.update_in(cx, |this, window, cx| {
                this.update_appearance(window, cx, |appearance| {
                    appearance.material = Material::CustomImage;
                    appearance.background_image = path.to_string_lossy().into_owned();
                });
            });
        })
        .detach();
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let a = self.appearance.clone();
        let mut body = v_flex().gap_4();

        // 控件先各自构造成局部变量，再交给 setting_row：
        // 若写成 setting_row(cx, …, self.segmented(cx, …))，参数从左到右求值，
        // `cx` 会先被不可变借用，后面需要可变借用就冲突了。
        let font_control = segmented(
            cx,
            "font",
            &FontChoice::ALL,
            a.font,
            |value| value.label(),
            |_| true,
            |appearance, value| appearance.font = value,
        );
        let material_control = segmented(
            cx,
            "material",
            &Material::ALL,
            a.material,
            |value| value.label(),
            |_| true,
            |appearance, value| appearance.material = value,
        );
        let background_path = if a.background_image.trim().is_empty() {
            SharedString::from("未设置")
        } else {
            SharedString::from(a.background_image.trim().to_string())
        };
        let image_control = h_flex()
            .gap_2()
            .child(
                Button::new("pick-background")
                    .label("选择…")
                    .with_size(Size::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.choose_background_image(window, cx);
                    })),
            )
            .child(
                div()
                    .max_w(px(260.))
                    .overflow_hidden()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(background_path),
            )
            .into_any_element();
        let opacity_control = self.percent_control(
            cx,
            "bg-opacity",
            a.background_opacity,
            &self.opacity_slider,
            |appearance, value| {
                appearance.background_opacity = value;
            },
        );
        let lightness_control = self.percent_control(
            cx,
            "lightness",
            a.lightness,
            &self.lightness_slider,
            |appearance, value| {
                appearance.lightness = value;
            },
        );
        let titlebar_control = segmented(
            cx,
            "titlebar",
            &TitlebarPosition::ALL,
            a.titlebar_position,
            |value| value.label(),
            |value| value.implemented(),
            |appearance, value| appearance.titlebar_position = value,
        );
        let tab_control = segmented(
            cx,
            "tablayout",
            &TabLayout::ALL,
            a.tab_layout,
            |value| value.label(),
            |_| true,
            |appearance, value| appearance.tab_layout = value,
        );
        let animations_on = a.animations;
        let animations_control = h_flex()
            .child(
                Switch::new("animations")
                    .checked(animations_on)
                    .with_size(Size::Small)
                    .on_click(cx.listener(move |this, checked, window, cx| {
                        let value = *checked;
                        this.update_appearance(window, cx, |appearance| {
                            appearance.animations = value;
                        });
                    })),
            )
            .into_any_element();
        let accent_control = self.accent_swatches(cx);
        let locked = a.lock_window_color;
        let lock_control = h_flex()
            .child(
                Switch::new("lock-color")
                    .checked(locked)
                    .with_size(Size::Small)
                    .on_click(cx.listener(move |this, checked, window, cx| {
                        let value = *checked;
                        this.update_appearance(window, cx, |appearance| {
                            appearance.lock_window_color = value;
                        });
                    })),
            )
            .into_any_element();
        let version = div()
            .text_xs()
            .text_color(cx.theme().colors.muted_foreground)
            .child(env!("CARGO_PKG_VERSION"))
            .into_any_element();

        // --- 外观 ---
        let mut look = card(cx).gap_0();
        look = look.child(section_title("外观", cx));
        look = look.child(setting_row(
            cx,
            "应用字体",
            "选择应用界面字体，修改后立即生效。",
            font_control,
        ));
        look = look.child(section_divider(cx));
        look = look.child(setting_row(
            cx,
            "窗口材质",
            "透明 / 亚克力 / 模糊 需要系统合成支持，Windows 下走 DWM。",
            material_control,
        ));
        look = look.child(section_divider(cx));
        look = look.child(setting_row(
            cx,
            "自定义背景图",
            "选一张图片铺满窗口；选完自动切到「自定义背景图」材质。",
            image_control,
        ));
        look = look.child(section_divider(cx));
        look = look.child(setting_row(
            cx,
            "背景不透明度",
            "数值越低，桌面内容透出得越多；材质为「关闭」时恒为不透明。",
            opacity_control,
        ));
        look = look.child(section_divider(cx));
        look = look.child(setting_row(
            cx,
            "明暗",
            "液态玻璃不再区分深色 / 浅色主题，明暗在这里连续调节。",
            lightness_control,
        ));
        body = body.child(look);

        // --- 布局与动画 ---
        let mut layout = card(cx).gap_0();
        layout = layout.child(section_title("布局与动画", cx));
        layout = layout.child(setting_row(
            cx,
            "标题栏位置",
            "标题栏显示在窗口的顶部或底部；左右两侧的竖排标题栏尚未实现。",
            titlebar_control,
        ));
        layout = layout.child(section_divider(cx));
        layout = layout.child(setting_row(
            cx,
            "Tab 栏布局",
            "主导航放在左侧常驻侧栏，或标题栏下方的横向 Tab 条。",
            tab_control,
        ));
        layout = layout.child(section_divider(cx));
        layout = layout.child(setting_row(
            cx,
            "动画与动效",
            "管理界面中的过渡与微动效。关闭后交互立即切换。",
            animations_control,
        ));
        body = body.child(layout);

        // --- 主题 ---
        let mut theme_card = card(cx).gap_0();
        theme_card = theme_card.child(section_title("主题", cx));
        theme_card = theme_card.child(setting_row(
            cx,
            "主题颜色",
            "只影响开关、进度与强调文字，界面主体保持中性。",
            accent_control,
        ));
        theme_card = theme_card.child(section_divider(cx));
        theme_card = theme_card.child(setting_row(
            cx,
            "锁定窗口颜色",
            "开启后窗口底色不再随「明暗」变化，保持当前取值。",
            lock_control,
        ));
        body = body.child(theme_card);

        // --- 关于 ---
        let mut about = card(cx).gap_0();
        about = about.child(section_title("关于", cx));
        about = about.child(setting_row(
            cx,
            "Névé 粒雪",
            "PCL2 式 MPV 内核播放器管理器。界面风格取自 UI/modern_glass_zh。",
            version,
        ));
        body = body.child(about);

        body.into_any_element()
    }

    /// 按步进调整实验室参数，并把预设标记为「自定义」。
    fn adjust_glass(&mut self, param: GlassParam, delta: f32) {
        let (min, max) = param.range();
        let value = (param.read(&self.glass_spec) + delta).clamp(min, max);
        param.write(&mut self.glass_spec, value);
        self.glass_preset = None;
    }

    /// 玻璃实验室：五种预设对照 + 四个参数的实时步进调节。
    ///
    /// 刻意只做「预览」：参数不写进 `appearance`，也不改全局 `ui::card()`，
    /// 免得把实验室里调过头的高色散带到整个界面上。
    fn render_glass_lab(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let g = theme::current_glass(cx);
        let ratio = self.appearance.lightness_ratio();
        let fg = t.colors.foreground;
        // 实测：近白玻璃面板上 muted_foreground 只有 3.06:1，AA 正文要 4.5:1。
        // 本页说明文字统一用主色，层级靠字号 / 字重区分（同 AGENTS.md 的既有做法）。
        let regular = glass::GlassSpec::regular();

        // 预设选择行。
        // 用组件库的 panel / pill / surface / preset_card 各搭一处，
        // 实验室同时也是组件库四个入口的活示例。
        let mut preset_row = glass::panel(&regular, &g, ratio).gap_2().p_2();
        for (index, preset) in glass::GlassPreset::ALL.iter().enumerate() {
            let preset = *preset;
            let selected = self.glass_preset == Some(preset);
            let id = SharedString::from(format!("glass-preset-{index}"));
            let button = Button::new(id)
                .label(preset.label())
                .with_size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.glass_preset = Some(preset);
                    this.glass_spec = preset.spec();
                    cx.notify();
                }));
            preset_row = preset_row.child(if selected { button.primary() } else { button });
        }
        let preset_card = glass::preset_card(glass::GlassPreset::Regular, &g, ratio)
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("材质预设"),
            )
            .child(preset_row)
            .child(
                div().text_xs().text_color(fg).child(
                    self.glass_preset
                        .map(glass::GlassPreset::description)
                        .unwrap_or("在当前参数上手动微调，未对应任何预设。"),
                ),
            );

        // 实时预览：这块卡用当前调出来的 spec 渲染。
        let layers = glass::resolve::resolve(&self.glass_spec, &g, ratio);
        let preview = glass::card(&self.glass_spec, &g, ratio)
            .min_h(px(160.))
            .justify_center()
            .gap_2()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("液态玻璃预览"),
            )
            .child(div().text_xs().text_color(fg).child(format!(
                "边缘 {} 层 · 高光角 {:.0}° · 面层 alpha {:.2}",
                layers.shadows.len(),
                layers.gradient_angle,
                layers.gradient_start.a,
            )))
            .child(
                div()
                    .text_xs()
                    .text_color(fg)
                    .child("背景由窗口层的系统合成提供，玻璃本身只画表面与边缘。"),
            );

        // 参数步进：每格 1px 或 1%，与设置页滑杆的 1% 精度一致。
        let mut param_rows = v_flex().gap_2();
        for (index, param) in GlassParam::ALL.iter().enumerate() {
            let param = *param;
            let value = param.read(&self.glass_spec);
            let dec = Button::new(SharedString::from(format!("glass-dec-{index}")))
                .label("−")
                .with_size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.adjust_glass(param, -param.step());
                    cx.notify();
                }));
            let inc = Button::new(SharedString::from(format!("glass-inc-{index}")))
                .label("+")
                .with_size(Size::Small)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.adjust_glass(param, param.step());
                    cx.notify();
                }));
            param_rows = param_rows.child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .py_1()
                    .child(
                        div()
                            .w(px(96.))
                            .text_xs()
                            .text_color(fg)
                            .child(param.label()),
                    )
                    .child(
                        div()
                            .w(px(190.))
                            .text_xs()
                            .text_color(fg)
                            .child(param.hint()),
                    )
                    .child(
                        glass::pill(&glass::GlassSpec::vibrant(), &g, ratio).child(
                            div()
                                .w(px(64.))
                                .text_xs()
                                .text_color(fg)
                                .child(param.display(value)),
                        ),
                    )
                    .child(dec)
                    .child(inc),
            );
        }
        let param_card = glass::card(&regular, &g, ratio)
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("参数（每格 1px / 1%）"),
            )
            .child(param_rows);

        // 说明直接落在半透窗口底色上，按 AGENTS.md 的对比度约定用主色。
        v_flex()
            .gap_4()
            .child(preset_card)
            .child(preview)
            .child(param_card)
            .child(
                glass::surface(&glass::GlassSpec::frosted(), &g, ratio)
                    .p_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(fg)
                            .child("参数模型取自 WebGL 折射、iOS 私有玻璃滤镜、Android Backdrop、纯 CSS 多重内高光与油猴脚本的模糊配方；GPUI 没有自定义 shader 与背景模糊，边缘以对称 inset 亮边近似。详见 docs/液态玻璃组件库.md。"),
                    ),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // 脚本页
    // -----------------------------------------------------------------------

    fn render_scripts(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let secondary = t.colors.secondary;

        if self.panels.is_empty() {
            let action = Button::new("scripts-rescan-empty")
                .label("重新扫描")
                .primary()
                .with_size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)))
                .into_any_element();
            return empty_state(
                "未检测到 MPV 内核播放器",
                "脚本页按播放器分组展示 scripts/ 下的脚本、启停状态与依赖。安装播放器后重新扫描。",
                Some(action),
                cx,
            )
            .into_any_element();
        }

        let mut body = v_flex().gap_4();

        // --- 播放器选择 ---
        let mut picker = h_flex().flex_wrap().items_center().gap_2();
        for (idx, panel) in self.panels.iter().enumerate() {
            let label = format!("{}（{} 脚本）", panel.name, panel.scripts.len());
            picker = picker.child(
                chip(
                    SharedString::from(format!("script-player-{idx}")),
                    label,
                    idx == self.script_player,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_script_player(idx, cx))),
            );
        }
        body = body.child(
            card(cx)
                .gap_2()
                .child(section_title("选择播放器", cx))
                .child(picker),
        );

        let Some(panel) = self.panels.get(self.script_player) else {
            return body.into_any_element();
        };
        let player_idx = self.script_player;
        let enabled = panel.scripts.iter().filter(|script| script.enabled).count();
        let disabled = panel.scripts.len().saturating_sub(enabled);
        let with_conf = panel
            .scripts
            .iter()
            .filter(|script| script.has_script_opt)
            .count();
        let installed = panel.uosc.installed;
        let conf_exists = panel.uosc.conf_exists;
        let commit = panel
            .uosc
            .commit
            .clone()
            .unwrap_or_else(|| "未知".to_string());
        let dir_label = panel.config_dir_label.clone();

        body = body.child(
            h_flex()
                .gap_3()
                .child(stat_card(
                    panel.scripts.len().to_string(),
                    "已安装脚本",
                    "含目录型与单文件脚本".to_string(),
                    cx,
                ))
                .child(stat_card(
                    enabled.to_string(),
                    "已启用",
                    ".lua 才会被 mpv 加载".to_string(),
                    cx,
                ))
                .child(stat_card(
                    disabled.to_string(),
                    "已停用",
                    "重命名为 .lua.disabled".to_string(),
                    cx,
                ))
                .child(stat_card(
                    panel.deps.len().to_string(),
                    "依赖问题",
                    "已知依赖表扫描结果".to_string(),
                    cx,
                )),
        );

        // --- 脚本清单 ---
        let mut list = card(cx).gap_2();
        list = list.child(section_title(
            format!("脚本清单 · {} 个带 script-opts · {}", with_conf, dir_label),
            cx,
        ));
        if panel.scripts.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("该配置目录下没有 scripts/，或没有可用的 .lua / main.lua 入口。"),
            );
        } else {
            for (script_idx, script) in panel.scripts.iter().enumerate() {
                let name = script.name.clone();
                let path_label = script.path.display().to_string();
                let sync_name = name.clone();
                let mut row = h_flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(
                        div()
                            .w(px(148.))
                            .flex_none()
                            .text_xs()
                            .text_color(if script.enabled { fg } else { muted })
                            .child(name),
                    )
                    .child(
                        div()
                            .w(px(62.))
                            .flex_none()
                            .when(script.has_script_opt, |cell| {
                                cell.child(badge("有 conf", muted, secondary))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .child(path_label),
                    )
                    .child(
                        Switch::new(SharedString::from(format!(
                            "script-sw-{player_idx}-{script_idx}"
                        )))
                        .checked(script.enabled)
                        .with_size(Size::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_script(player_idx, script_idx, cx)
                        })),
                    );
                row = row.child(
                    Button::new(SharedString::from(format!(
                        "script-sync-{player_idx}-{script_idx}"
                    )))
                    .label("同步到…")
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_sync_for_script(player_idx, sync_name.clone(), cx)
                    })),
                );
                list = list.child(row);
            }
            list =
                list.child(div().text_xs().text_color(muted).child(
                    "开关直接重命名入口文件；「同步到…」会带入「备份与同步」页生成差异计划。",
                ));
        }
        body = body.child(list);

        // --- 依赖问题 ---
        if !panel.deps.is_empty() {
            let mut deps = card(cx).gap_2();
            deps = deps.child(section_title("依赖关系", cx));
            for issue in &panel.deps {
                deps = deps.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().text_xs().text_color(t.colors.warning).child("!"))
                        .child(div().text_xs().text_color(t.colors.warning).child(format!(
                            "{} 缺少 {}",
                            issue.script,
                            issue.missing.join("、")
                        ))),
                );
            }
            body = body.child(deps);
        }

        // --- uosc 专项 ---
        let mut uosc = card(cx).gap_2();
        uosc = uosc.child(section_title("uosc 专项管理", cx));
        uosc = uosc.child(div().text_xs().text_color(muted).child(format!(
            "状态：{} · uosc.conf {} · commit {}",
            if installed { "已安装" } else { "未安装" },
            if conf_exists { "存在" } else { "缺失" },
            commit
        )));
        uosc = uosc.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .child(
                    Button::new("scripts-uosc-install")
                        .label(if installed {
                            "更新 uosc"
                        } else {
                            "安装 uosc"
                        })
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if installed {
                                this.update(player_idx, cx)
                            } else {
                                this.install(player_idx, cx)
                            }
                        })),
                )
                .child(
                    Button::new("scripts-uosc-undo")
                        .label("撤回 uosc.conf")
                        .with_size(Size::XSmall)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.undo_uosc_conf(player_idx, cx)),
                        ),
                )
                .child(
                    Button::new("scripts-uosc-skin")
                        .label("查看皮肤预览")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Skins;
                            cx.notify();
                        })),
                ),
        );
        body = body.child(uosc);
        body.into_any_element()
    }

    // -----------------------------------------------------------------------
    // 滤镜页
    // -----------------------------------------------------------------------

    fn render_filters(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let secondary = t.colors.secondary;
        let primary = t.colors.primary;
        let success = t.colors.success;
        let warning = t.colors.warning;

        if self.filter_catalogs.is_empty() {
            let action = Button::new("filters-rescan-empty")
                .label("重新扫描")
                .primary()
                .with_size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)))
                .into_any_element();
            return empty_state(
                "未检测到 MPV 内核播放器",
                "滤镜页读取 input.conf 的 #menu: 标注与 mpv.conf 的 [Profile] 配置组。安装播放器后重新扫描。",
                Some(action),
                cx,
            )
            .into_any_element();
        }

        let mut body = v_flex().gap_4();

        // --- 播放器选择 ---
        let mut picker = h_flex().flex_wrap().items_center().gap_2();
        for (idx, panel) in self.panels.iter().enumerate() {
            let entries = self
                .filter_catalogs
                .get(idx)
                .map(|c| c.entries.len() + c.profiles.len())
                .unwrap_or(0);
            picker = picker.child(
                chip(
                    SharedString::from(format!("filter-player-{idx}")),
                    format!("{}（{} 项）", panel.name, entries),
                    idx == self.filter_player,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_filter_player(idx, cx))),
            );
        }
        body = body.child(
            card(cx)
                .gap_2()
                .child(section_title("选择播放器", cx))
                .child(picker),
        );

        let Some(catalog) = self.filter_catalogs.get(self.filter_player) else {
            return body.into_any_element();
        };

        body = body.child(
            h_flex()
                .gap_3()
                .child(stat_card(
                    catalog.count(FilterKind::VideoFilter).to_string(),
                    "视频滤镜",
                    "vf toggle 菜单行".to_string(),
                    cx,
                ))
                .child(stat_card(
                    catalog.count(FilterKind::Shader).to_string(),
                    "着色器",
                    "glsl-shaders 菜单行".to_string(),
                    cx,
                ))
                .child(stat_card(
                    catalog.count(FilterKind::Profile).to_string(),
                    "配置组",
                    "mpv.conf [Profile]".to_string(),
                    cx,
                ))
                .child(stat_card(
                    catalog.enabled_count().to_string(),
                    "当前启用",
                    format!("shaders/ 下 {} 个 GLSL", catalog.shader_files.len()),
                    cx,
                )),
        );

        if let Some(error) = &catalog.error {
            body = body.child(
                card(cx).child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().text_xs().text_color(warning).child("!"))
                        .child(div().text_xs().text_color(warning).child(error.clone())),
                ),
            );
        }

        // --- 分类 / 过滤 ---
        let mut tabs = h_flex().flex_wrap().items_center().gap_2();
        for kind in FilterKind::ALL {
            tabs = tabs.child(
                chip(
                    SharedString::from(format!("filter-tab-{}", kind.label())),
                    format!("{} · {}", kind.label(), catalog.count(kind)),
                    kind == self.filter_tab,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_filter_tab(kind, cx))),
            );
        }
        tabs = tabs.child(
            chip(
                SharedString::from("filter-enabled-only"),
                if self.filter_enabled_only {
                    "✓ 只看已启用"
                } else {
                    "只看已启用"
                },
                self.filter_enabled_only,
                cx,
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_filter_enabled_only(cx))),
        );
        body = body.child(
            card(cx)
                .gap_2()
                .child(section_title("切换滤镜 / 着色器 / 配置组", cx))
                .child(tabs),
        );

        // --- 条目清单 ---
        let mut list = card(cx).gap_2();
        list = list.child(section_title(
            format!(
                "{} · {} · 切换即注释目标行 · {}",
                self.filter_tab.label(),
                if catalog.editable() {
                    "可切换"
                } else {
                    "只读"
                },
                catalog.input_path.display()
            ),
            cx,
        ));

        if self.filter_tab == FilterKind::Profile {
            if catalog.profiles.is_empty() {
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("mpv.conf 里没有 [Profile] 配置组。"),
                );
            }
            for (profile_idx, profile) in catalog.profiles.iter().enumerate() {
                let name = profile.name.clone();
                list =
                    list.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .py_1()
                            .child(
                                div()
                                    .w(px(150.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(fg)
                                    .child(format!("[{name}]")),
                            )
                            .child(
                                div()
                                    .w(px(150.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(profile.description.clone()),
                            )
                            .child(div().flex_1().min_w_0().text_xs().text_color(muted).child(
                                format!(
                                    "{} 项配置 · {} 个着色器 · 第 {} 行",
                                    profile.option_count,
                                    profile.shaders.len(),
                                    profile.header_line + 1
                                ),
                            ))
                            .child(
                                Switch::new(SharedString::from(format!(
                                    "filter-profile-{profile_idx}"
                                )))
                                .checked(profile.enabled)
                                .with_size(Size::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.toggle_filter_profile(profile_idx, cx)
                                    },
                                )),
                            ),
                    );
            }
        } else {
            let mut shown: Vec<(usize, &FilterEntry)> = catalog
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.kind == self.filter_tab)
                .filter(|(_, entry)| !self.filter_enabled_only || entry.enabled)
                .collect();
            let total = shown.len();
            let limit = if self.filter_all {
                total
            } else {
                total.min(14)
            };
            shown.truncate(limit);
            if total == 0 {
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("这个分类下没有条目。切换播放器或关掉「只看已启用」。"),
                );
            }
            for (entry_idx, entry) in shown {
                let name = entry.name.clone();
                let target = entry.target_label();
                let mut row = h_flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(
                        div()
                            .w(px(172.))
                            .flex_none()
                            .text_xs()
                            .text_color(if entry.enabled { fg } else { muted })
                            .child(name),
                    )
                    .child(badge(entry.category.clone(), muted, secondary))
                    .when_some(entry.shortcut.clone(), |this, key| {
                        this.child(badge(key, primary, secondary))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(muted)
                            .child(format!(
                                "第 {} 行 · {}",
                                entry.line_no + 1,
                                target.unwrap_or_else(|| entry.command.clone())
                            )),
                    )
                    .child(
                        Switch::new(SharedString::from(format!("filter-entry-{entry_idx}")))
                            .checked(entry.enabled)
                            .with_size(Size::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_filter_entry(entry_idx, cx)
                            })),
                    );
                row = row.child(
                    Button::new(SharedString::from(format!("filter-preview-{entry_idx}")))
                        .label("预览")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.preview_filter_entry(entry_idx, cx)
                        })),
                );
                list = list.child(row);
            }
            if total > limit {
                list = list.child(
                    Button::new("filter-expand")
                        .label(format!("展开全部 {total}"))
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_filter_all(cx))),
                );
            } else if self.filter_all && total > 14 {
                list = list.child(
                    Button::new("filter-collapse")
                        .label("收起")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_filter_all(cx))),
                );
            }
        }
        body = body.child(list);

        // --- 生效着色器 + 撤回 ---
        let mut tools = card(cx).gap_2();
        tools = tools.child(section_title("当前生效的 glsl-shaders", cx));
        if catalog.active_shaders.is_empty() {
            tools = tools.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("mpv.conf 里没有生效的 glsl-shaders 行。"),
            );
        } else {
            for shader in catalog.active_shaders.iter().take(8) {
                tools = tools.child(
                    h_flex()
                        .gap_2()
                        .child(div().text_xs().text_color(success).child("•"))
                        .child(div().text_xs().text_color(fg).child(shader.clone())),
                );
            }
        }
        let input_op = "input.conf".to_string();
        let mpv_op = "mpv.conf".to_string();
        tools = tools.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .pt_2()
                .child(
                    Button::new("filter-undo-input")
                        .label("撤回 input.conf 最近一次")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.undo_operation(input_op.clone(), cx)
                        })),
                )
                .child(
                    Button::new("filter-undo-mpv")
                        .label("撤回 mpv.conf 最近一次")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.undo_operation(mpv_op.clone(), cx)
                        })),
                )
                .child(
                    Button::new("filter-rescan")
                        .label("重新扫描")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| this.rescan(cx))),
                ),
        );
        body = body.child(tools);

        body = body.child(
            card(cx).gap_1().child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("切换沿用整合包作者的习惯：只注释 / 取消注释目标行，不改写命令、不重排配置、不删文件。写前必经备份，写后用 conf 解析器做字节级往返自检；混合行尾或非 UTF-8 一律禁用切换。"),
            ),
        );
        body.into_any_element()
    }

    // -----------------------------------------------------------------------
    // 皮肤页：按 uosc.conf 真实绘制 mpv 播放器 UI
    // -----------------------------------------------------------------------

    fn render_skins(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let secondary = t.colors.secondary;
        let primary = t.colors.primary;

        if self.skin_presets.is_empty() {
            let action = Button::new("skins-rescan-empty")
                .label("重新扫描")
                .primary()
                .with_size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.rescan(cx)))
                .into_any_element();
            return empty_state(
                "没有可用的皮肤方案",
                "皮肤页读取各整合包的 script-opts/uosc.conf 绘制预览。安装播放器后重新扫描。",
                Some(action),
                cx,
            )
            .into_any_element();
        }

        let preset = self.skin_presets[self.skin_selected].clone();
        let layout = preset.layout.clone();
        let tone = self.preview_tone;
        let filter_label = self.preview_filter.clone();
        let mut body = v_flex().gap_4();

        // --- 预览画布 ---
        let mut preview = card(cx).gap_2();
        preview = preview.child(section_title(
            "mpv 播放器界面预览 · 颜色与控件来自第三方皮肤配置",
            cx,
        ));
        preview = preview.child(mpv_preview::render_mpv_preview(
            &preset,
            tone,
            filter_label.as_deref(),
            cx,
        ));

        let mut tones = h_flex().flex_wrap().items_center().gap_2();
        for candidate in [
            PreviewTone::Normal,
            PreviewTone::Warm,
            PreviewTone::Cool,
            PreviewTone::Bright,
            PreviewTone::Soft,
            PreviewTone::Mirror,
        ] {
            tones = tones.child(
                chip(
                    SharedString::from(format!("skin-tone-{}", candidate.label())),
                    candidate.label(),
                    tone == candidate && filter_label.is_none(),
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_preview_tone(candidate, cx))),
            );
        }
        preview = preview.child(tones);
        if let Some(name) = filter_label.clone() {
            preview = preview.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(badge(format!("当前预览滤镜：{name}"), primary, secondary))
                    .child(
                        Button::new("skin-clear-filter")
                            .label("清除")
                            .with_size(Size::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_preview_tone(PreviewTone::Normal, cx)
                            })),
                    ),
            );
        }
        body = body.child(preview);

        // --- 预览里画了什么 ---
        // 只列画布上真正画出来的那些：真实 `controls=` 的条目大多带可见性条件。
        let sample_state = PlaybackState::SAMPLE_VIDEO;
        let shown_controls = layout
            .controls
            .iter()
            .filter(|item| item.visible_in(&sample_state))
            .count();
        let controls: Vec<String> = layout
            .controls
            .iter()
            .filter(|item| item.visible_in(&sample_state))
            .take(12)
            .map(|item| item.label())
            .collect();
        let mut explanation = card(cx).gap_1();
        explanation = explanation.child(section_title("预览里画了什么", cx));
        for line in [
            format!(
                "UI 提供者：{} · {}",
                preset.kind.label(),
                preset.kind.hint()
            ),
            format!(
                "顶栏：{} · {}px · 左上角两行小字（标题{} · 窗口按钮{}）",
                layout.top_bar,
                layout.top_bar_size,
                if layout.top_bar_title { "开" } else { "关" },
                if layout.top_bar_controls {
                    "开"
                } else {
                    "关"
                }
            ),
            format!(
                "时间轴：{} · {}px（按展开态画）· 底槽不透明度 {} · 已播放段用前景色、时间戳反色",
                layout.timeline_style, layout.timeline_size, layout.opacity.timeline
            ),
            format!(
                "控制条：{}px 见方裸图标 · 间距 {} · 外边距 {} · 底色不透明度 {}",
                layout.controls_size,
                layout.controls_spacing,
                layout.controls_margin,
                layout.opacity.controls
            ),
            format!(
                "可见性：按 `<video>` / `<idle>` / `<has_chapter>` 等条件求值（示例画面按「有视频 + 有音轨 + 有字幕 + 有章节」），当前可见 {} 项",
                shown_controls
            ),
            format!("控制条元素：{}", controls.join(" / ")),
            format!(
                "菜单：居中 · {}px/项 · 最窄 {}px · 圆角 {}px · 缩放 {}×",
                layout.menu_item_height, layout.menu_min_width, layout.border_radius, layout.scale
            ),
            format!("配色：{}", layout.palette.summary()),
        ] {
            explanation =
                explanation.child(div().text_xs().text_color(fg).child(format!("• {line}")));
        }
        explanation = explanation.child(
            div()
                .text_xs()
                .text_color(muted)
                .child("近似说明：图标直接加载整合包 fonts/ 下的 MaterialIconsRound-Regular.otf，用与 uosc 相同的连字渲染，字形一致；差异只在光栅化（hinting / 抗锯齿）与 libass 不同。GPUI 没有文字描边与 shader，滤镜对画面的影响用色调近似，不假装真的跑了 GLSL。"),
        );
        body = body.child(explanation);

        // --- 方案列表 ---
        let mut presets = card(cx).gap_2();
        presets = presets.child(section_title(
            format!("皮肤方案 · {} 套共存", self.skin_presets.len()),
            cx,
        ));
        for (idx, item) in self.skin_presets.iter().enumerate() {
            let selected = idx == self.skin_selected;
            presets = presets.child(
                h_flex()
                    .id(ElementId::Name(SharedString::from(format!(
                        "skin-row-{idx}-{}",
                        item.key()
                    ))))
                    .items_center()
                    .gap_3()
                    .py_1()
                    .px_2()
                    .rounded(px(8.))
                    .when(selected, move |this| this.bg(secondary))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.select_skin(idx, cx)))
                    .child(mpv_preview::render_palette_swatch(item.layout.palette))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_xs().text_color(fg).child(item.name.clone()))
                            .child(div().text_xs().text_color(muted).child(item.note.clone())),
                    )
                    .child(badge(item.kind.label(), primary, secondary)),
            );
        }
        body = body.child(presets);

        // --- 应用 ---
        let mut apply = card(cx).gap_2();
        apply = apply.child(section_title("应用皮肤（写入目标播放器的 mpv.conf）", cx));
        let mut target_picker = h_flex().flex_wrap().items_center().gap_2();
        for (idx, panel) in self.panels.iter().enumerate() {
            target_picker = target_picker.child(
                chip(
                    SharedString::from(format!("skin-target-{idx}")),
                    panel.name.clone(),
                    idx == self.skin_player,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_skin_player(idx, cx))),
            );
        }
        apply = apply.child(target_picker);
        apply = apply.child(
            div()
                .text_xs()
                .text_color(muted)
                .child("遵循 FR-10「单一 OSC 提供者」：uosc 需要 osc=no；内置 OSC 则把该行注释掉。绝不删除用户文件，写入前自动备份。"),
        );
        apply = apply.child(
            Button::new("skin-apply")
                .label(format!(
                    "应用「{}」到 {}",
                    preset.name,
                    self.player_name(self.skin_player)
                ))
                .primary()
                .with_size(Size::Small)
                .on_click(cx.listener(|this, _, _, cx| this.apply_selected_skin(cx))),
        );
        body = body.child(apply);
        body.into_any_element()
    }

    // -----------------------------------------------------------------------
    // 备份与同步页
    // -----------------------------------------------------------------------

    fn render_backup(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let fg = t.colors.foreground;
        let muted = t.colors.muted_foreground;
        let secondary = t.colors.secondary;
        let primary = t.colors.primary;
        let success = t.colors.success;
        let warning = t.colors.warning;

        let total_bytes: u64 = self
            .backup_records
            .iter()
            .filter_map(BackupRecord::backup_size)
            .sum();
        let mut body = v_flex().gap_4();

        body = body.child(
            h_flex()
                .gap_3()
                .child(stat_card(
                    self.backup_operations.len().to_string(),
                    "操作分组",
                    "每次写入按文件分目录".to_string(),
                    cx,
                ))
                .child(stat_card(
                    self.backup_records.len().to_string(),
                    "备份记录",
                    "新 → 旧统一排序".to_string(),
                    cx,
                ))
                .child(stat_card(
                    human_size(total_bytes),
                    "备份占用",
                    "副本文件总大小".to_string(),
                    cx,
                ))
                .child(stat_card(
                    self.policy_label().replace("冲突策略：", ""),
                    "同步冲突策略",
                    self.policy_label().to_string(),
                    cx,
                )),
        );

        // --- 跨包同步 ---
        let mut sync = card(cx).gap_2();
        sync = sync.child(section_title("跨整合包同步 · 先生成计划再执行", cx));
        if self.panels.len() < 2 {
            sync = sync.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("跨包同步需要至少两个带配置目录的播放器；当前只检测到一个。"),
            );
        } else {
            let mut src_row = h_flex().flex_wrap().items_center().gap_2();
            src_row = src_row.child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child("源"),
            );
            for (idx, panel) in self.panels.iter().enumerate() {
                src_row = src_row.child(
                    chip(
                        SharedString::from(format!("sync-src-{idx}")),
                        panel.name.clone(),
                        idx == self.sync_src,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.set_sync_src(idx, cx))),
                );
            }
            let mut dst_row = h_flex().flex_wrap().items_center().gap_2();
            dst_row = dst_row.child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child("目标"),
            );
            for (idx, panel) in self.panels.iter().enumerate() {
                dst_row = dst_row.child(
                    chip(
                        SharedString::from(format!("sync-dst-{idx}")),
                        panel.name.clone(),
                        idx == self.sync_dst,
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.set_sync_dst(idx, cx))),
                );
            }
            sync = sync.child(src_row).child(dst_row);

            let script_names: Vec<String> = self
                .panels
                .get(self.sync_src)
                .map(|panel| panel.scripts.iter().map(|s| s.name.clone()).collect())
                .unwrap_or_default();
            let mut script_row = h_flex().flex_wrap().items_center().gap_2();
            script_row = script_row.child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child("脚本"),
            );
            if script_names.is_empty() {
                script_row = script_row.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("源播放器没有可同步的脚本"),
                );
            }
            for name in script_names {
                let selected = self.sync_script_name.as_deref() == Some(name.as_str());
                let captured = name.clone();
                script_row =
                    script_row.child(
                        chip(
                            SharedString::from(format!("sync-script-{name}")),
                            name,
                            selected,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_sync_script(captured.clone(), cx)
                        })),
                    );
            }
            sync = sync.child(script_row);

            sync = sync.child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .pt_2()
                    .child(
                        Button::new("sync-policy")
                            .label(self.policy_label())
                            .with_size(Size::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| this.cycle_policy(cx))),
                    )
                    .child(
                        Button::new("sync-plan")
                            .label("生成同步计划")
                            .with_size(Size::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| this.build_sync_plan(cx))),
                    ),
            );

            if let Some(plan) = &self.sync_plan {
                sync = sync.child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .child(badge(format!("{} 文件", plan.entries.len()), fg, secondary))
                        .child(badge(
                            format!("新增 {}", plan.count(SyncKind::New)),
                            success,
                            secondary,
                        ))
                        .child(badge(
                            format!("一致 {}", plan.count(SyncKind::Identical)),
                            muted,
                            secondary,
                        ))
                        .child(badge(
                            format!("冲突 {}", plan.count(SyncKind::Conflict)),
                            warning,
                            secondary,
                        )),
                );
                for entry in plan.entries.iter().take(10) {
                    let label = match entry.kind {
                        SyncKind::New => "新增",
                        SyncKind::Identical => "一致",
                        SyncKind::Conflict => "冲突",
                    };
                    let color = match entry.kind {
                        SyncKind::New => success,
                        SyncKind::Identical => muted,
                        SyncKind::Conflict => warning,
                    };
                    sync = sync.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .w(px(32.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(color)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(fg)
                                    .child(entry.relative.display().to_string()),
                            ),
                    );
                }
                if plan.entries.len() > 10 {
                    sync = sync.child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("…还有 {} 个文件", plan.entries.len() - 10)),
                    );
                }
                sync = sync.child(
                    Button::new("sync-execute")
                        .label("执行同步（覆盖前自动备份）")
                        .primary()
                        .with_size(Size::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.execute_sync_plan(cx))),
                );
            } else {
                sync = sync.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("尚未生成计划。执行前会列出新增 / 一致 / 冲突的文件，避免盲写。"),
                );
            }
        }
        body = body.child(sync);

        // --- 备份记录 ---
        let total = self.backup_records.len();
        let shown = if self.backup_all {
            total
        } else {
            total.min(10)
        };
        let mut records = card(cx).gap_2();
        records = records.child(
            h_flex()
                .items_center()
                .gap_2()
                .child(section_title(format!("备份记录 · {total} 条",), cx))
                .child(div().flex_1())
                .child(
                    Button::new("backup-refresh")
                        .label("刷新")
                        .with_size(Size::XSmall)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_backups(cx))),
                ),
        );
        if total == 0 {
            records = records.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("还没有备份记录。任何写入（配置编辑、滤镜切换、皮肤应用、同步覆盖）都会先在这里留一份副本。"),
            );
        }
        for (idx, record) in self.backup_records.iter().take(shown).enumerate() {
            let size = record
                .backup_size()
                .map(human_size)
                .unwrap_or_else(|| "—".to_string());
            records = records.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(badge(record.operation.clone(), primary, secondary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(fg)
                            .child(record.original_path.display().to_string()),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .flex_none()
                            .text_xs()
                            .text_color(muted)
                            .child(record.age_label()),
                    )
                    .child(
                        div()
                            .w(px(72.))
                            .flex_none()
                            .text_xs()
                            .text_color(muted)
                            .child(size),
                    )
                    .child(
                        Button::new(SharedString::from(format!("backup-restore-{idx}")))
                            .label("恢复")
                            .with_size(Size::XSmall)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.restore_backup(idx, cx)),
                            ),
                    ),
            );
        }
        if total > shown {
            records = records.child(
                Button::new("backup-expand")
                    .label(format!("展开全部 {total}"))
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_backup_all(cx))),
            );
        } else if self.backup_all && total > 10 {
            records = records.child(
                Button::new("backup-collapse")
                    .label("收起")
                    .with_size(Size::XSmall)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_backup_all(cx))),
            );
        }
        body = body.child(records);

        body = body.child(
            card(cx).gap_1().child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("目录布局：backups/<操作>/<时间戳>/<文件名>，同目录 .neve-orig 记录原始绝对路径。恢复也是一次写入：会先把当前状态另存一份，保证恢复本身仍可撤回。"),
            ),
        );
        body.into_any_element()
    }
}

// ---------------------------------------------------------------------------
// 设置页控件
// ---------------------------------------------------------------------------

fn segmented<T: Copy + PartialEq + 'static>(
    cx: &mut Context<AppShell>,
    id_prefix: &'static str,
    all: &'static [T],
    current: T,
    label: fn(&T) -> &'static str,
    enabled: fn(&T) -> bool,
    apply: fn(&mut Appearance, T),
) -> AnyElement {
    let track_bg = cx.theme().colors.secondary;
    let mut row = h_flex().gap_1().p_1().rounded(px(10.)).bg(track_bg);
    for item in all {
        let value = *item;
        let selected = value == current;
        let usable = enabled(&value);
        let mut button = seg_button(
            SharedString::from(format!("{id_prefix}-{}", label(&value))),
            label(&value),
            selected,
            usable,
            cx,
        );
        if usable {
            button = button.on_click(cx.listener(move |this, _, window, cx| {
                this.update_appearance(window, cx, |appearance| apply(appearance, value));
            }));
        }
        row = row.child(button);
    }
    row.into_any_element()
}

/// 一行设置：左侧标题 + 说明，右侧控件。
fn setting_row(
    cx: &App,
    title: &'static str,
    description: &'static str,
    control: AnyElement,
) -> Div {
    let t = cx.theme();
    h_flex()
        .items_center()
        .gap_4()
        .py_3()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_sm().text_color(t.colors.foreground).child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(t.colors.muted_foreground)
                        .child(description),
                ),
        )
        .child(control)
}

/// 四个新页面共用的可选胶囊：返回 `Stateful<Div>`，调用方再挂 `.on_click`。
fn chip(
    id: SharedString,
    label: impl Into<SharedString>,
    selected: bool,
    cx: &App,
) -> gpui_kit::Stateful<Div> {
    let t = cx.theme();
    h_flex()
        .id(ElementId::Name(id))
        .h(px(24.))
        .px_2()
        .items_center()
        .flex_none()
        .rounded(px(6.))
        .text_xs()
        .bg(if selected {
            t.colors.primary
        } else {
            t.colors.secondary
        })
        .text_color(if selected {
            t.colors.primary_foreground
        } else {
            t.colors.foreground
        })
        .cursor_pointer()
        .child(label.into())
}

/// 备份记录的人可读体积。
fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.;
    const MB: f64 = KB * KB;
    let value = bytes as f64;
    if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 分段控件的一个按钮。
fn seg_button(
    id: SharedString,
    label: &'static str,
    selected: bool,
    enabled: bool,
    cx: &App,
) -> gpui_kit::Stateful<Div> {
    let t = cx.theme();
    let (fg, bg) = if !enabled {
        (t.colors.muted_foreground.opacity(0.6), None)
    } else if selected {
        (t.colors.primary_foreground, Some(t.colors.primary))
    } else {
        (t.colors.foreground, None)
    };
    h_flex()
        .id(ElementId::Name(id))
        .h(px(24.))
        .px_3()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .text_xs()
        .text_color(fg)
        .when_some(bg, |this, color| this.bg(color))
        .when(enabled && !selected, |this| {
            this.cursor_pointer()
                .hover(|style| style.bg(t.colors.secondary))
        })
        .child(label)
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Overview => self.render_overview(cx),
            Page::Players => self.render_players(cx),
            Page::Scripts => self.render_scripts(cx),
            Page::Filters => self.render_filters(cx),
            Page::Skins => self.render_skins(cx),
            Page::Configs => self.render_configs(cx),
            Page::Backup => self.render_backup(cx),
            Page::Settings => self.render_settings(cx),
            Page::GlassLab => self.render_glass_lab(cx),
        };
        let top_bar = self.render_title_bar(window, cx);
        let header = self.render_page_header(cx);
        let tab_layout = self.appearance.tab_layout;
        let titlebar_at_bottom = self.appearance.titlebar_position == TitlebarPosition::Bottom;
        let sidebar = matches!(tab_layout, TabLayout::Sidebar).then(|| self.render_sidebar(cx));
        let tab_strip = matches!(tab_layout, TabLayout::TopBar).then(|| self.render_tab_strip(cx));
        let font = self.appearance.font.family();
        let t = cx.theme();
        let g = theme::current_glass(cx);

        // 背景层：只有一层斜向渐变（角部装饰光斑已移除，见 AGENTS.md）。
        // 背景整体带 alpha：材质为透明/亚克力时窗口层已开启系统合成，
        // 这里留出透明度，桌面内容才能真的透进来。
        let background = linear_gradient(
            150.,
            linear_color_stop(
                theme::color(g.background_start).opacity(g.background_alpha),
                0.,
            ),
            linear_color_stop(
                theme::color(g.background_end).opacity(g.background_alpha),
                1.,
            ),
        );

        let mut main = h_flex().flex_1().min_h_0().items_stretch();
        if let Some(sidebar) = sidebar {
            main = main.child(sidebar);
        }
        let mut column = v_flex().flex_1().min_w_0().min_h_0();
        if let Some(tab_strip) = tab_strip {
            column = column.child(tab_strip);
        }
        column = column
            .child(header)
            // 滚动容器：内容区高度受窗口约束，超长列表在此滚动。
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_6()
                    .py_4()
                    .overflow_y_scrollbar()
                    .child(content),
            );
        main = main.child(column);

        // 标题栏位置：顶部（默认）或底部。标题栏是同一个元素，只换挂载位置。
        let mut shell = v_flex().size_full();
        shell = if titlebar_at_bottom {
            shell.child(main).child(top_bar)
        } else {
            shell.child(top_bar).child(main)
        };

        // 根容器显式铺满并给定底色与默认文字色：文字色沿样式树继承到子节点。
        // 底色只有薄薄一层渐变，其余交给窗口层的系统合成，桌面才透得出来。
        let root = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(background)
            .text_color(t.colors.foreground)
            .when_some(self.background_layer(g), |this, image| this.child(image))
            .child(shell);
        match font {
            Some(family) => root.font_family(family),
            None => root,
        }
    }
}
