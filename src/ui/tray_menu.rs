//! ui::tray_menu —— 任务栏托盘 + 玻璃右键菜单
//!
//! 菜单交互与视觉 1:1 复刻 [QcClip](https://github.com/mosheng1/QcClip)
//! （Apache-2.0）的托盘菜单：条目高 30px、圆角 4px、悬停铺语义强调底色、
//! 分隔线留白 9px、版本号脚注居中禁用，菜单填充跟随外观设置的
//! 不透明度，DWM 亚克力从弹窗底下透出来。
//!
//! QcClip 依赖手写 Win32 FFI（全局鼠标钩子、ShowWindowAsync、边框改写），
//! Névé 的 `unsafe_code = "forbid"` 不允许照搬，安全等价映射如下：
//!
//! | QcClip（FFI）                | Névé（安全 API）                          |
//! |------------------------------|-------------------------------------------|
//! | 全局鼠标钩子关菜单           | 轮询 `is_window_active`，失活即关（120ms）|
//! | `ShowWindowAsync` 隐藏窗口   | `minimize_window()`（收进任务栏）         |
//! | `IsIconic + SW_RESTORE`      | `activate_window()`（恢复并置前）         |
//! | 系统弹窗 + DWM 圆角          | `WindowKind::PopUp` + 自绘 8px 圆角       |
//!
//! 已知差异：点击标题栏 ✕ 会真正销毁主窗口（QcClip 是隐藏到托盘），
//! 之后托盘左键无法唤回，属当前阶段的取舍。
//!
//! 托盘图标为程序化绘制的品牌件（绿色圆盘 + 白色雪晶），
//! 不走语义令牌——托盘是系统托盘里的 OS 资产，见 AGENTS.md 例外条款。

use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Global, IntoElement as _,
    ParentElement as _, Pixels, Point, Render, SharedString, Styled as _, Window,
    WindowBounds, WindowHandle, WindowKind, WindowOptions, div, open_window, point, px, size,
};

use super::AppShell;
use super::theme;

// ---------------------------------------------------------------------------
// 1:1 复刻 QcClip 菜单的尺寸常量（源值以 rem/13 表示，此处直接取像素等值）
// ---------------------------------------------------------------------------

/// 条目高度（QcClip: 30/13rem）。
const ITEM_HEIGHT: f32 = 30.0;
/// 分隔行高度：1px 线 + 上下留白（QcClip: 9/13rem）。
const SEPARATOR_HEIGHT: f32 = 9.0;
/// 分隔线左右留白（QcClip: 3/13rem）。
const SEPARATOR_MARGIN: f32 = 3.0;
/// 菜单整体上下内边距（QcClip: 5/13rem）。
const PADDING_Y: f32 = 5.0;
/// 菜单固定宽度。
const MENU_WIDTH: f32 = 220.0;
/// 图标列宽（QcClip: 28/13rem）。
const ICON_COLUMN: f32 = 28.0;
/// 图标位圆点直径（QcClip: 8/13rem）。
const DOT_SIZE: f32 = 8.0;
/// 文字后的伸缩空隙最小宽（QcClip: 12/13rem）。
const TRAILING_MIN: f32 = 12.0;
/// 勾选列宽（QcClip: 22/13rem），本菜单无可勾选项，仅占位保持节奏。
const CHECK_COLUMN: f32 = 22.0;
/// 条目圆角。
const ITEM_RADIUS: f32 = 4.0;
/// 菜单面板圆角（Windows 10 无系统圆角，自绘补齐）。
const MENU_RADIUS: f32 = 8.0;
/// 菜单字号。
const TEXT_SIZE: f32 = 13.0;
/// 失活检测轮询间隔。
const WATCH_INTERVAL: Duration = Duration::from_millis(120);

// ---------------------------------------------------------------------------
// 托盘服务
// ---------------------------------------------------------------------------

/// 托盘全局：持有托盘图标、主窗口句柄与玻璃菜单窗口句柄。
pub struct TrayService {
    _icon: tray_icon::TrayIcon,
    main_window: Option<WindowHandle<AppShell>>,
    /// 主窗口当前是否可见（未被最小化）。minimize 是安全 API，
    /// 无法收到系统回调，改由标题栏按钮同步此状态。
    main_window_shown: bool,
    /// 当前打开的托盘菜单窗口。
    menu: Option<WindowHandle<TrayMenuView>>,
    /// 菜单代际：每开一次菜单自增，用于让旧菜单的失活监视器自动退场。
    generation: u64,
}

impl Global for TrayService {}

/// 装配托盘。在主窗口打开之后调用，传入其句柄供左键切换显示。
pub fn install(main_window: Option<WindowHandle<AppShell>>, cx: &mut App) {
    let icon = match build_tray_icon() {
        Ok(icon) => icon,
        Err(error) => {
            eprintln!("[tray] {error}");
            return;
        }
    };
    let tray = match tray_icon::TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip("Névé — MPV 管理器")
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(false)
        .build()
    {
        Ok(tray) => tray,
        Err(error) => {
            eprintln!("[tray] 创建托盘图标失败：{error}");
            return;
        }
    };
    cx.set_global(TrayService {
        _icon: tray,
        main_window,
        main_window_shown: true,
        menu: None,
        generation: 0,
    });

    // QcClip 同款桥接：托盘事件产生在 Win32 消息线程，
    // 经无界异步通道转投 GPUI 主线程处理。
    let (sender, receiver) = async_channel::unbounded::<TrayClick>();
    tray_icon::TrayIconEvent::set_event_handler(Some(move |event| {
        if let Some(click) = tray_click(event) {
            let _ = sender.try_send(click);
        }
    }));
    cx.spawn(async move |cx| {
        while let Ok(click) = receiver.recv().await {
            let _ = cx.update(|cx| handle_click(click, cx));
        }
    })
    .detach();
}

/// 标题栏最小化按钮的同步点：托盘左键据此决定恢复还是最小化。
pub fn note_main_window_minimized(cx: &mut App) {
    if cx.try_global::<TrayService>().is_some() {
        cx.update_global::<TrayService, _>(|service, _| service.main_window_shown = false);
    }
}

struct TrayClick {
    right: bool,
    /// 物理像素坐标，托盘图标在主显示器上。
    position: (f32, f32),
}

fn tray_click(event: tray_icon::TrayIconEvent) -> Option<TrayClick> {
    let tray_icon::TrayIconEvent::Click {
        position,
        button,
        button_state: tray_icon::MouseButtonState::Up,
        ..
    } = event
    else {
        return None;
    };
    let right = match button {
        tray_icon::MouseButton::Left => false,
        tray_icon::MouseButton::Right => true,
        _ => return None,
    };
    if !position.x.is_finite() || !position.y.is_finite() {
        return None;
    }
    Some(TrayClick {
        right,
        position: (position.x as f32, position.y as f32),
    })
}

fn handle_click(click: TrayClick, cx: &mut App) {
    if click.right {
        toggle_menu(click.position, cx);
    } else {
        toggle_main_window(cx);
    }
}

/// 托盘左键：主窗口最小化则恢复置前，否则最小化。
pub fn toggle_main_window(cx: &mut App) {
    let (handle, shown) = {
        let Some(service) = cx.try_global::<TrayService>() else {
            return;
        };
        let Some(handle) = service.main_window else {
            return;
        };
        (handle, service.main_window_shown)
    };
    let result = handle.update(cx, |_, window, _| {
        if shown {
            window.minimize_window();
        } else {
            window.activate_window();
        }
    });
    match result {
        Ok(()) => {
            cx.update_global::<TrayService, _>(|service, _| service.main_window_shown = !shown);
        }
        Err(error) => eprintln!("[tray] 切换主窗口显示状态失败：{error}"),
    }
}

/// 右键：菜单开着就关掉（再点一次图标 = 切换），否则打开。
fn toggle_menu(anchor_physical: (f32, f32), cx: &mut App) {
    let existing = cx
        .try_global::<TrayService>()
        .and_then(|service| service.menu);
    if let Some(handle) = existing {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
        cx.update_global::<TrayService, _>(|service, _| service.menu = None);
        return;
    }
    open_menu(anchor_physical, cx);
}

fn open_menu(anchor_physical: (f32, f32), cx: &mut App) {
    // 托盘事件给的是物理像素，窗口定位用逻辑像素；
    // 托盘与主窗口同在主显示器，缩放系数直接取自主窗口。
    let scale = main_window_scale(cx);
    let anchor = point(
        px(anchor_physical.0 / scale),
        px(anchor_physical.1 / scale),
    );

    let entries = menu_entries();
    let menu_width = px(MENU_WIDTH);
    let menu_height_px = px(menu_height(&entries));
    let screen = cx
        .primary_display()
        .map(|display| display.bounds())
        .unwrap_or_else(|| Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1920.), px(1080.)),
        });
    let bounds = tray_menu_bounds(anchor, menu_width, menu_height_px, screen);

    let appearance = theme::appearance(cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: super::window_background(appearance.material),
        ..Default::default()
    };
    match open_window(options, cx, |_window, cx| cx.new(|_cx| TrayMenuView)) {
        Ok(handle) => {
            let generation = cx.update_global::<TrayService, _>(|service, _| {
                service.generation += 1;
                service.menu = Some(handle);
                service.generation
            });
            spawn_deactivation_watcher(handle, generation, cx);
        }
        Err(error) => eprintln!("[tray] 打开托盘菜单失败：{error}"),
    }
}

fn main_window_scale(cx: &mut App) -> f32 {
    cx.try_global::<TrayService>()
        .and_then(|service| service.main_window)
        .and_then(|handle| handle.update(cx, |_, window, _| window.scale_factor()).ok())
        .unwrap_or(1.0)
}

/// QcClip 同款四候选定位：优先在锚点上方偏右展开（菜单左下角贴住点击位置），
/// 放不下依次回退，最后钳制到屏幕内。锚点与屏幕均为逻辑像素。
fn tray_menu_bounds(
    anchor: Point<Pixels>,
    menu_width: Pixels,
    menu_height: Pixels,
    screen: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let menu_size = size(menu_width, menu_height);
    let candidates = [
        point(anchor.x, anchor.y - menu_height),
        point(anchor.x - menu_width, anchor.y - menu_height),
        point(anchor.x, anchor.y),
        point(anchor.x - menu_width, anchor.y),
    ];
    let fits = |origin: Point<Pixels>| {
        origin.x >= screen.origin.x
            && origin.y >= screen.origin.y
            && origin.x + menu_width <= screen.origin.x + screen.size.width
            && origin.y + menu_height <= screen.origin.y + screen.size.height
    };
    if let Some(origin) = candidates.into_iter().find(|origin| fits(*origin)) {
        return Bounds {
            origin,
            size: menu_size,
        };
    }
    // 放不下：钳制到屏幕内。Pixels 没有 Ord，数值运算退回 f32。
    let (screen_x, screen_y) = (f32::from(screen.origin.x), f32::from(screen.origin.y));
    let (screen_width, screen_height) =
        (f32::from(screen.size.width), f32::from(screen.size.height));
    Bounds {
        origin: point(
            px(f32::from(anchor.x)
                .max(screen_x)
                .min(screen_x + screen_width - f32::from(menu_width))),
            px(f32::from(anchor.y)
                .max(screen_y)
                .min(screen_y + screen_height - f32::from(menu_height))),
        ),
        size: menu_size,
    }
}

/// QcClip 靠 Win32 全局鼠标钩子感知「点击了菜单外部」；
/// Névé 禁用 unsafe，改为监视窗口失活：用户点到任何其他窗口（或桌面）
/// 之后菜单失去焦点，一个轮询周期内自动关闭。
fn spawn_deactivation_watcher(handle: WindowHandle<TrayMenuView>, generation: u64, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(WATCH_INTERVAL).await;
            let Ok(active) = handle.update(cx, |_, window, _| window.is_window_active()) else {
                break;
            };
            if !active {
                let _ = cx.update(|cx| {
                    let current = cx.update_global::<TrayService, _>(|service, _| {
                        if service.generation == generation {
                            service.menu = None;
                            true
                        } else {
                            false
                        }
                    });
                    if current {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                });
                break;
            }
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// 菜单数据模型
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum TrayAction {
    ToggleMainWindow,
    Quit,
}

enum TrayMenuEntry {
    Action {
        label: SharedString,
        action: TrayAction,
    },
    Separator,
    /// 居中禁用的脚注（版本号），QcClip 菜单同款。
    Footer { label: SharedString },
}

fn menu_entries() -> Vec<TrayMenuEntry> {
    vec![
        TrayMenuEntry::Action {
            label: "显示 / 隐藏主窗口".into(),
            action: TrayAction::ToggleMainWindow,
        },
        TrayMenuEntry::Separator,
        TrayMenuEntry::Action {
            label: "退出 Névé".into(),
            action: TrayAction::Quit,
        },
        TrayMenuEntry::Separator,
        TrayMenuEntry::Footer {
            label: format!("Névé v{}", env!("CARGO_PKG_VERSION")).into(),
        },
    ]
}

/// 菜单窗口高度 = 上下内边距 + 各条目行高之和。
fn menu_height(entries: &[TrayMenuEntry]) -> f32 {
    let content: f32 = entries
        .iter()
        .map(|entry| match entry {
            TrayMenuEntry::Separator => SEPARATOR_HEIGHT,
            _ => ITEM_HEIGHT,
        })
        .sum();
    content + PADDING_Y * 2.0
}

fn perform_tray_action(action: TrayAction, cx: &mut App) {
    match action {
        TrayAction::ToggleMainWindow => toggle_main_window(cx),
        TrayAction::Quit => cx.quit(),
    }
}

// ---------------------------------------------------------------------------
// 菜单视图
// ---------------------------------------------------------------------------

struct TrayMenuView;

impl Render for TrayMenuView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entries = menu_entries();
        let items: Vec<AnyElement> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| render_entry(index, entry, cx))
            .collect();

        let colors = cx.theme().colors;
        let popover_background = colors.popover;
        let popover_foreground = colors.popover_foreground;
        let border_color = colors.border;

        div()
            .id("tray-menu-root")
            .size_full()
            .on_mouse_down_out(cx.listener(|_, _, window, _| window.remove_window()))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .rounded(px(MENU_RADIUS))
                    .border_1()
                    .border_color(border_color)
                    .bg(popover_background)
                    .flex()
                    .flex_col()
                    .p(px(PADDING_Y))
                    .text_size(px(TEXT_SIZE))
                    .text_color(popover_foreground)
                    .children(items),
            )
    }
}

/// 单个条目，尺寸与配色逐项对照 QcClip 的 `render_item`。
fn render_entry(index: usize, entry: &TrayMenuEntry, cx: &mut Context<TrayMenuView>) -> AnyElement {
    // hover / 事件闭包都要求 'static，语义色必须先复制成值再进闭包。
    let colors = cx.theme().colors;
    let (foreground, muted_foreground) = (colors.popover_foreground, colors.muted_foreground);
    let (hover_background, hover_foreground) = (colors.accent, colors.accent_foreground);
    let border = colors.border;
    match entry {
        TrayMenuEntry::Action { label, action } => {
            let action = *action;
            div()
                .id(("tray-menu-item", index as u64))
                .w_full()
                .h(px(ITEM_HEIGHT))
                .flex_none()
                .flex()
                .items_center()
                .rounded(px(ITEM_RADIUS))
                .cursor_pointer()
                .text_color(foreground)
                .hover(move |style| style.bg(hover_background).text_color(hover_foreground))
                .on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(move |_, _, window, cx| {
                        window.prevent_default();
                        perform_tray_action(action, cx);
                        window.remove_window();
                    }),
                )
                .child(
                    div()
                        .w(px(ICON_COLUMN))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(DOT_SIZE)).rounded_full().bg(muted_foreground)),
                )
                .child(div().whitespace_nowrap().flex_none().child(label.clone()))
                .child(div().flex_1().min_w(px(TRAILING_MIN)))
                .child(div().w(px(CHECK_COLUMN)))
                .into_any_element()
        }
        TrayMenuEntry::Separator => div()
            .h(px(SEPARATOR_HEIGHT))
            .flex_none()
            .px(px(SEPARATOR_MARGIN))
            .flex()
            .items_center()
            .child(div().h(px(1.)).w_full().bg(border))
            .into_any_element(),
        TrayMenuEntry::Footer { label } => div()
            .w_full()
            .h(px(ITEM_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .rounded(px(ITEM_RADIUS))
            .opacity(0.5)
            .text_color(muted_foreground)
            .child(div().flex_1().text_center().px(px(8.)).child(label.clone()))
            .into_any_element(),
    }
}

// ---------------------------------------------------------------------------
// 托盘图标（程序化绘制）
// ---------------------------------------------------------------------------

/// 32×32 托盘图标：主题绿圆盘 + 白色六向雪晶（Névé 取自法语「粒雪」）。
/// 不引入图片资产与图像解码依赖，纯 Rust 逐像素绘制并带 1px 抗锯齿。
/// 绿值取自 `Accent::Green.swatch()`，是品牌件，不随主题变化。
fn build_tray_icon() -> Result<tray_icon::Icon, String> {
    const SIZE: u32 = 32;
    const DISC: [u8; 3] = [0x8f, 0xbf, 0x4a];
    const SNOW: [u8; 3] = [0xff, 0xff, 0xff];

    let center = (SIZE as f32 - 0.5) / 2.0;
    let radius = center - 1.0;
    // 三条过圆心的星芒（0°、60°、120°）合成六向雪晶。
    let spokes: [(f32, f32); 3] = [0.0_f32, 1.0, 2.0].map(|index| {
        let angle = index * std::f32::consts::FRAC_PI_3;
        (angle.cos(), angle.sin())
    });
    let half_length = radius * 0.72;
    let stroke_half_width = 1.15_f32;

    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            let disc_alpha = (radius + 0.5 - distance).clamp(0.0, 1.0);

            let mut flake_alpha = 0.0_f32;
            for (normal_x, normal_y) in spokes {
                let along = (dx * normal_x + dy * normal_y).clamp(-half_length, half_length);
                let offset_x = dx - along * normal_x;
                let offset_y = dy - along * normal_y;
                let distance_to_spoke =
                    (offset_x * offset_x + offset_y * offset_y).sqrt();
                flake_alpha = flake_alpha.max((stroke_half_width - distance_to_spoke).clamp(0.0, 1.0));
            }

            let mix = |base: u8, top: u8| {
                (base as f32 * (1.0 - flake_alpha) + top as f32 * flake_alpha) as u8
            };
            let (red, green, blue) = (mix(DISC[0], SNOW[0]), mix(DISC[1], SNOW[1]), mix(DISC[2], SNOW[2]));
            rgba.extend_from_slice(&[red, green, blue, (disc_alpha * 255.0) as u8]);
        }
    }
    tray_icon::Icon::from_rgba(rgba, SIZE, SIZE)
        .map_err(|error| format!("转换托盘图标失败：{error}"))
}
