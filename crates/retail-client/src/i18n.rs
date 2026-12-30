//! Interface languages. Source strings are English and double as keys; each
//! row of `TABLE` gives the other languages in `Lang` order. A string with no
//! row (or a language with no entry) shows in English.

use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

/// The setting: a fixed language, or whatever the system uses
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LangPref {
    #[default]
    System,
    En,
    Ko,
    Ja,
    Zh,
    Es,
}

impl LangPref {
    pub const ALL: [LangPref; 6] = [
        LangPref::System,
        LangPref::En,
        LangPref::Ko,
        LangPref::Ja,
        LangPref::Zh,
        LangPref::Es,
    ];

    /// The name shown in the picker, in its own language
    pub fn label(self) -> &'static str {
        match self {
            LangPref::System => tr("System"),
            LangPref::En => "English",
            LangPref::Ko => "한국어",
            LangPref::Ja => "日本語",
            LangPref::Zh => "简体中文",
            LangPref::Es => "Español",
        }
    }

    pub fn parse(s: &str) -> Option<LangPref> {
        Some(match s.get(..2)?.to_ascii_lowercase().as_str() {
            "en" => LangPref::En,
            "ko" => LangPref::Ko,
            "ja" => LangPref::Ja,
            "zh" => LangPref::Zh,
            "es" => LangPref::Es,
            _ => return None,
        })
    }
}

/// 0 English, then the columns of `TABLE`
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// The language in use (never `System`)
pub fn current() -> LangPref {
    [
        LangPref::En,
        LangPref::Ko,
        LangPref::Ja,
        LangPref::Zh,
        LangPref::Es,
    ][CURRENT.load(Ordering::Relaxed) as usize]
}

pub fn set(pref: LangPref) {
    let lang = match pref {
        LangPref::System => system().unwrap_or(LangPref::En),
        p => p,
    };
    let i = match lang {
        LangPref::Ko => 1,
        LangPref::Ja => 2,
        LangPref::Zh => 3,
        LangPref::Es => 4,
        _ => 0,
    };
    CURRENT.store(i, Ordering::Relaxed);
}

/// The user's interface language, if it is one of ours
#[cfg(windows)]
fn system() -> Option<LangPref> {
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        // The primary language is the low 10 bits of the LANGID
        match unsafe { GetUserDefaultUILanguage() } & 0x3ff {
            0x09 => Some(LangPref::En),
            0x12 => Some(LangPref::Ko),
            0x11 => Some(LangPref::Ja),
            0x04 => Some(LangPref::Zh),
            0x0a => Some(LangPref::Es),
            _ => None,
        }
    }
}

#[cfg(not(windows))]
fn system() -> Option<LangPref> {
    {
        for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(v) = std::env::var(var)
                && !v.is_empty()
                && v != "C"
                && v != "POSIX"
            {
                return LangPref::parse(&v);
            }
        }
        // Apps started from the Dock or launchd get no LANG
        #[cfg(target_os = "macos")]
        if let Ok(out) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = text.split('"').nth(1) {
                return LangPref::parse(first);
            }
        }
        None
    }
}

/// `en` in the current language
pub fn tr(en: &'static str) -> &'static str {
    let i = CURRENT.load(Ordering::Relaxed) as usize;
    if i == 0 {
        return en;
    }
    TABLE
        .iter()
        .find(|row| row[0] == en)
        .map_or(en, |row| row[i])
}

/// `en` in each language, to see whether it fits where it is shown
pub fn in_all(en: &str) -> [&'static str; 5] {
    let row = TABLE.iter().find(|row| row[0] == en);
    *row.unwrap_or_else(|| panic!("not in the table: {en}"))
}

/// `tr` with `{name}` placeholders filled in
pub fn trf(en: &'static str, args: &[(&str, &dyn Display)]) -> String {
    let mut s = tr(en).to_string();
    for (name, value) in args {
        s = s.replace(&format!("{{{name}}}"), &value.to_string());
    }
    s
}

#[rustfmt::skip]
const TABLE: &[[&str; 5]] = &[
    // [English, 한국어, 日本語, 简体中文, Español]
    // Android
    ["Android did not allow the VPN. Press Connect and allow it.", "VPN 연결이 허용되지 않았습니다. 연결을 누르고 허용해 주세요.", "VPN 接続が許可されていません。「接続」を押して許可してください。", "未获得 VPN 权限。请点按“连接”并允许。", "Android no permitió la VPN. Pulsa Conectar y acéptala."],
    ["This phone's name", "이 휴대폰의 이름", "このスマートフォンの名前", "此手机的名称", "Nombre de este teléfono"],
    ["Files from other devices", "다른 기기에서 온 파일", "他のデバイスからのファイル", "来自其他设备的文件", "Archivos de otros dispositivos"],
    ["Send to a device", "기기로 보내기", "デバイスに送る", "发送到设备", "Enviar a un dispositivo"],
    ["Connect first to send files.", "파일을 보내려면 먼저 연결하세요.", "ファイルを送るには先に接続してください。", "请先连接再发送文件。", "Conéctate primero para enviar archivos."],
    ["Send files…", "파일 보내기…", "ファイルを送る…", "发送文件…", "Enviar archivos…"],
    ["Disconnect", "연결 끊기", "切断", "断开连接", "Desconectar"],
    // General
    ["System", "시스템", "システム", "跟随系统", "Sistema"],
    ["Light", "밝게", "ライト", "浅色", "Claro"],
    ["Dark", "어둡게", "ダーク", "深色", "Oscuro"],
    ["Settings", "설정", "設定", "设置", "Ajustes"],
    ["Manage server", "서버 관리", "サーバー管理", "管理服务器", "Gestionar servidor"],
    ["Open retail", "retail 열기", "retail を開く", "打开 retail", "Abrir retail"],
    ["Reconnect", "다시 연결", "再接続", "重新连接", "Reconectar"],
    ["Reconnecting…", "다시 연결하는 중…", "再接続中…", "正在重新连接…", "Reconectando…"],
    ["Not used", "사용 안 함", "使用しない", "不使用", "Sin usar"],
    ["Quit", "종료", "終了", "退出", "Salir"],
    ["Connected", "연결됨", "接続済み", "已连接", "Conectado"],
    ["Not connected", "연결 안 됨", "未接続", "未连接", "Sin conexión"],
    ["Connecting…", "연결하는 중…", "接続中…", "正在连接…", "Conectando…"],
    ["Connect", "연결", "接続", "连接", "Conectar"],
    ["Cancel", "취소", "キャンセル", "取消", "Cancelar"],
    ["This device", "이 기기", "このデバイス", "本设备", "Este dispositivo"],
    ["Devices", "기기", "デバイス", "设备", "Dispositivos"],
    ["{online} of {total} connected", "{total}대 중 {online}대 연결", "{total} 台中 {online} 台が接続中", "{online}/{total} 台已连接", "{online} de {total} conectados"],
    ["Copied {text}", "{text} 복사함", "{text} をコピーしました", "已复制 {text}", "{text} copiado"],
    ["Cut", "오려두기", "切り取り", "剪切", "Cortar"],
    ["Back", "뒤로", "戻る", "返回", "Atrás"],
    ["Copy", "복사", "コピー", "复制", "Copiar"],
    ["Paste", "붙여넣기", "貼り付け", "粘贴", "Pegar"],
    ["Select all", "모두 선택", "すべて選択", "全选", "Seleccionar todo"],
    ["Can't use the clipboard", "클립보드를 쓸 수 없습니다", "クリップボードを使用できません", "无法使用剪贴板", "No se puede usar el portapapeles"],

    // Daemon state
    ["retaild is not running", "retaild가 꺼져 있습니다", "retaild が起動していません", "retaild 未运行", "retaild no se está ejecutando"],
    ["Connecting to retaild…", "retaild에 연결하는 중…", "retaild に接続中…", "正在连接 retaild…", "Conectando con retaild…"],
    ["Checking retaild…", "retaild 확인 중…", "retaild を確認中…", "正在检查 retaild…", "Comprobando retaild…"],
    ["Run retaild.exe as administrator.", "retaild.exe를 관리자 권한으로 실행하세요.", "retaild.exe を管理者として実行してください。", "请以管理员身份运行 retaild.exe。", "Ejecuta retaild.exe como administrador."],
    ["Run retaild.exe as administrator, then try again.", "retaild.exe를 관리자 권한으로 실행한 뒤 다시 시도하세요.", "retaild.exe を管理者として実行してから、もう一度お試しください。", "请以管理员身份运行 retaild.exe，然后重试。", "Ejecuta retaild.exe como administrador y vuelve a intentarlo."],
    ["Run it with sudo retaild.", "sudo retaild로 실행하세요.", "sudo retaild で実行してください。", "请用 sudo retaild 运行。", "Ejecútalo con sudo retaild."],
    ["Start retaild", "retaild 시작", "retaild を起動", "启动 retaild", "Iniciar retaild"],
    ["Starting retaild…", "retaild를 시작하는 중…", "retaild を起動しています…", "正在启动 retaild…", "Iniciando retaild…"],
    ["Waiting for retaild to answer.", "retaild의 응답을 기다리고 있습니다.", "retaild の応答を待っています。", "正在等待 retaild 响应。", "Esperando a que retaild responda."],
    ["Restarting retail…", "retail을 다시 시작하는 중…", "retail を再起動しています…", "正在重新启动 retail…", "Reiniciando retail…"],
    ["The update is installed. retail starts again in a moment ({n} s).", "업데이트를 설치했습니다. 곧 retail이 다시 시작됩니다 ({n}초).", "アップデートをインストールしました。まもなく retail が再起動します ({n} 秒)。", "更新已安装。retail 即将重新启动（{n} 秒）。", "La actualización está instalada. retail se reiniciará en un momento ({n} s)."],
    ["retail did not start again after the update. Start it here.", "업데이트 후 retail이 다시 시작되지 않았습니다. 여기서 시작하세요.", "アップデート後に retail が再起動しませんでした。ここから起動してください。", "更新后 retail 未重新启动。请在此启动。", "retail no se reinició tras la actualización. Inícialo aquí."],
    ["Start it here, or run retaild.exe as administrator.", "여기서 시작하거나 retaild.exe를 관리자 권한으로 실행하세요.", "ここから起動するか、retaild.exe を管理者として実行してください。", "在此启动，或以管理员身份运行 retaild.exe。", "Inícialo aquí o ejecuta retaild.exe como administrador."],
    ["Start it here, or run it with sudo retaild.", "여기서 시작하거나 sudo retaild로 실행하세요.", "ここから起動するか、sudo retaild で実行してください。", "在此启动，或用 sudo retaild 运行。", "Inícialo aquí o ejecútalo con sudo retaild."],
    ["Downloading {done} / {total} MB", "내려받는 중 {done} / {total} MB", "ダウンロード中 {done} / {total} MB", "正在下载 {done} / {total} MB", "Descargando {done} / {total} MB"],
    ["Downloading {done} MB", "내려받는 중 {done} MB", "ダウンロード中 {done} MB", "正在下载 {done} MB", "Descargando {done} MB"],
    ["Checking the download…", "내려받은 파일을 확인하는 중…", "ダウンロードを確認しています…", "正在校验下载内容…", "Comprobando la descarga…"],
    ["Putting the new programs in place…", "새 프로그램으로 바꾸는 중…", "新しいプログラムに置き換えています…", "正在替换为新程序…", "Colocando los nuevos programas…"],
    ["Restarting…", "다시 시작하는 중…", "再起動しています…", "正在重新启动…", "Reiniciando…"],
    ["Administrator permission was not given.", "관리자 권한이 허용되지 않았습니다.", "管理者の許可が得られませんでした。", "未获得管理员权限。", "No se concedió el permiso de administrador."],
    ["retaild could not be started.", "retaild를 시작하지 못했습니다.", "retaild を起動できませんでした。", "无法启动 retaild。", "No se pudo iniciar retaild."],

    // Tray popup
    ["This device hasn't logged in yet", "이 기기는 아직 로그인하지 않았습니다", "このデバイスはまだログインしていません", "此设备尚未登录", "Este dispositivo aún no ha iniciado sesión"],
    ["Connect with an invite code to join the network.", "초대 코드로 연결하면 네트워크에 참여합니다.", "招待コードで接続するとネットワークに参加できます。", "使用邀请码连接即可加入网络。", "Conéctate con un código de invitación para unirte."],
    ["Log in…", "로그인…", "ログイン…", "登录…", "Iniciar sesión…"],
    ["The connection is off", "연결이 꺼져 있습니다", "接続はオフです", "连接已关闭", "La conexión está desactivada"],
    ["Turn on retail to connect to your other devices.", "retail을 켜면 다른 기기에 연결됩니다.", "retail をオンにすると他のデバイスに接続します。", "开启 retail 即可连接到其他设备。", "Activa retail para conectar tus dispositivos."],
    ["Starting…", "시작하는 중…", "起動中…", "正在启动…", "Iniciando…"],
    ["Login needed", "로그인 필요", "ログインが必要", "需要登录", "Requiere iniciar sesión"],
    ["Disconnected", "연결 꺼짐", "切断中", "已断开", "Desconectado"],
    ["Disconnecting…", "끊는 중…", "切断中…", "正在断开…", "Desconectando…"],
    ["Connected · internet via exit node", "연결됨 · 출구 노드로 인터넷 사용", "接続済み · 出口ノード経由でインターネット", "已连接 · 通过出口节点上网", "Conectado · vía nodo de salida"],
    ["Exit node offline · internet blocked", "출구 노드 꺼짐 · 인터넷 차단됨", "出口ノードがオフ · インターネット遮断中", "出口节点离线 · 已阻断上网", "Nodo de salida apagado · internet bloqueado"],
    ["Exit Node routing failed", "Exit Node 경로 설정 실패", "出口ノードの経路設定に失敗", "出口节点路由设置失败", "Falló la ruta del nodo de salida"],
    ["Connected · can't reach the server", "연결됨 · 서버에 닿지 않음", "接続済み · サーバーに到達できません", "已连接 · 无法访问服务器", "Conectado · sin acceso al servidor"],
    ["Click to copy", "눌러서 복사", "クリックでコピー", "点击复制", "Pulsa para copiar"],
    ["No other devices yet.", "아직 다른 기기가 없습니다.", "まだ他のデバイスはありません。", "还没有其他设备。", "Aún no hay otros dispositivos."],
    ["Direct", "직접", "直接", "直连", "Directa"],
    ["Relay", "릴레이", "リレー", "中继", "Relé"],
    ["Offline", "꺼짐", "オフライン", "离线", "Sin conexión"],
    ["{detail} · used as exit node", "{detail} · 출구 노드로 사용 중", "{detail} · 出口ノードとして使用中", "{detail} · 正用作出口节点", "{detail} · usado como nodo de salida"],
    ["{detail} · can be an exit node", "{detail} · 출구 노드 가능", "{detail} · 出口ノードにできます", "{detail} · 可作出口节点", "{detail} · puede ser nodo de salida"],
    ["Copy name", "이름 복사", "名前をコピー", "复制名称", "Copiar nombre"],
    ["Copy IP address", "IP 주소 복사", "IP アドレスをコピー", "复制 IP 地址", "Copiar dirección IP"],
    ["Stop using exit node", "출구 노드 사용 중지", "出口ノードの使用を停止", "停止使用出口节点", "Dejar de usar el nodo de salida"],
    ["Use as exit node", "출구 노드로 사용", "出口ノードとして使用", "用作出口节点", "Usar como nodo de salida"],
    ["{n} s ago", "{n}초 전", "{n} 秒前", "{n} 秒前", "hace {n} s"],
    ["{n} min ago", "{n}분 전", "{n} 分前", "{n} 分钟前", "hace {n} min"],
    ["{n} h ago", "{n}시간 전", "{n} 時間前", "{n} 小时前", "hace {n} h"],
    ["{n} d ago", "{n}일 전", "{n} 日前", "{n} 天前", "hace {n} d"],
    ["{n} s", "{n}초", "{n} 秒", "{n} 秒", "{n} s"],
    ["{n} min", "{n}분", "{n} 分", "{n} 分钟", "{n} min"],
    ["{h} h {m} min", "{h}시간 {m}분", "{h} 時間 {m} 分", "{h} 小时 {m} 分钟", "{h} h {m} min"],
    ["{d} d {h} h", "{d}일 {h}시간", "{d} 日 {h} 時間", "{d} 天 {h} 小时", "{d} d {h} h"],
    ["Connected for {time}", "{time}째 연결 중", "接続して {time}", "已连接 {time}", "Conectado hace {time}"],

    // Settings window
    ["{server} · connected", "{server}에 연결됨", "{server} に接続中", "已连接到 {server}", "Conectado a {server}"],
    ["Connection quality", "연결 품질", "接続の品質", "连接质量", "Calidad de la conexión"],
    ["Allowed to other devices", "다른 기기에 허용", "他のデバイスに許可", "允许其他设备", "Permitido a otros dispositivos"],
    ["{n} on", "{n}개 켜짐", "{n} 件オン", "已开启 {n} 项", "{n} activados"],
    ["All off", "모두 꺼짐", "すべてオフ", "全部关闭", "Todo desactivado"],
    ["App", "앱", "アプリ", "应用", "Aplicación"],
    ["Always accept files", "파일 항상 받기", "ファイルを常に受け取る", "始终接收文件", "Aceptar siempre archivos"],
    ["Those from my devices are saved without asking.", "내 기기에서 온 파일은 묻지 않고 받습니다.", "自分のデバイスからは確認せずに保存します。", "来自我的设备的文件直接保存，不询问。", "Los de mis equipos se guardan sin preguntar."],
    ["Connection", "연결", "接続", "连接", "Conexión"],
    ["Appearance", "화면", "外観", "外观", "Apariencia"],
    ["Language", "언어", "言語", "语言", "Idioma"],
    ["About", "버전", "バージョン", "关于", "Acerca de"],
    ["Exit node", "출구 노드", "出口ノード", "出口节点", "Nodo de salida"],
    ["Offer as exit node", "출구 노드로 제공", "出口ノードとして提供", "作为出口节点", "Ofrecer como nodo de salida"],
    ["Other devices can reach the internet through this one.", "다른 기기가 이 기기의 인터넷을 씁니다.", "他のデバイスがこのデバイス経由でインターネットを利用できます。", "其他设备可以通过本设备访问互联网。", "Otros dispositivos pueden usar internet a través de este."],
    ["Open a router port", "공유기 포트 열기", "ルーターのポートを開く", "打开路由器端口", "Abrir un puerto del router"],
    ["None", "없음", "なし", "无", "Ninguno"],
    ["Wake up", "켜기", "起動する", "唤醒", "Encender"],
    ["Waking {name}…", "{name} 켜는 중…", "{name} を起動しています…", "正在唤醒 {name}…", "Encendiendo {name}…"],
    ["File", "파일", "ファイル", "文件", "Archivo"],
    ["Folder", "폴더", "フォルダー", "文件夹", "Carpeta"],
    ["Find a device", "기기 찾기", "デバイスを検索", "查找设备", "Buscar un dispositivo"],
    ["No device by that name.", "그런 이름의 기기가 없습니다.", "その名前のデバイスはありません。", "没有这个名称的设备。", "No hay ningún dispositivo con ese nombre."],
    ["Drop to send to {device}", "놓으면 {device}에 보냅니다", "ドロップすると {device} に送ります", "松开即可发送给 {device}", "Suelta para enviar a {device}"],
    ["Or drop files and folders anywhere here.", "파일이나 폴더를 이 창에 끌어다 놓아도 됩니다.", "ファイルやフォルダーをここにドロップしても送れます。", "也可以把文件和文件夹拖到这里。", "También puedes soltar archivos y carpetas aquí."],
    ["Response time", "응답 시간", "応答時間", "响应时间", "Tiempo de respuesta"],
    ["The last {time}", "최근 {time}", "直近 {time}", "最近 {time}", "Últimos {time}"],
    ["Sent", "보낸 데이터", "送信", "已发送", "Enviado"],
    ["Received", "받은 데이터", "受信", "已接收", "Recibido"],
    ["Transfers", "파일 전송", "ファイル転送", "文件传输", "Transferencias"],
    ["Clear", "지우기", "消去", "清除", "Limpiar"],
    ["Close window", "창 닫기", "ウインドウを閉じる", "关闭窗口", "Cerrar ventana"],
    ["Edit", "편집", "編集", "编辑", "Edición"],
    ["Asked the network to wake {name}. It can take a minute.", "{name}에 켜기 요청을 보냈습니다. 1분쯤 걸릴 수 있습니다.", "{name} の起動を依頼しました。1 分ほどかかることがあります。", "已请求唤醒 {name}，可能需要一分钟。", "Se pidió encender {name}. Puede tardar un minuto."],
    ["Invite one from Manage server.", "서버 관리에서 기기를 초대하세요.", "「サーバー管理」からデバイスを招待してください。", "在“管理服务器”中邀请设备。", "Invita uno desde Administrar servidor."],
    ["Send a file or folder…", "파일·폴더 보내기…", "ファイル・フォルダーを送る…", "发送文件或文件夹…", "Enviar archivo o carpeta…"],
    ["Choose a file or folder to send to {device}", "{device}에 보낼 파일 또는 폴더 선택", "{device} に送るファイルかフォルダーを選択", "选择要发送给 {device} 的文件或文件夹", "Elige un archivo o una carpeta para {device}"],
    ["{from} wants to send you {name} ({size}).", "{from}에서 파일을 보내려고 합니다: {name} ({size})", "{from} が {name}（{size}）を送ろうとしています。", "{from} 想发送 {name}（{size}）给你。", "{from} quiere enviarte {name} ({size})."],
    ["Accept", "받기", "受け取る", "接收", "Aceptar"],
    ["Decline", "거절", "断る", "拒绝", "Rechazar"],
    ["File from {device}", "{device}에서 온 파일", "{device} からのファイル", "来自 {device} 的文件", "Archivo de {device}"],
    ["Receiving {name}…", "{name} 받는 중…", "{name} を受信中…", "正在接收 {name}…", "Recibiendo {name}…"],
    ["Waiting for {device} to accept {name}…", "{device}에서 수락하기를 기다리는 중: {name}", "{device} が {name} を受け取るのを待っています…", "等待 {device} 接收 {name}…", "Esperando a que {device} acepte {name}…"],
    ["Sending {name} to {device}…", "{device}에 {name} 보내는 중…", "{device} に {name} を送信中…", "正在向 {device} 发送 {name}…", "Enviando {name} a {device}…"],
    ["{time} left", "{time} 남음", "残り {time}", "剩余 {time}", "quedan {time}"],
    ["Saved {name} in Downloads.", "다운로드 폴더에 저장했습니다: {name}", "{name} をダウンロードに保存しました。", "已将 {name} 保存到下载文件夹。", "{name} se guardó en Descargas."],
    ["Receiving {name} from {device}…", "{device}에서 {name} 받는 중…", "{device} から {name} を受信中…", "正在从 {device} 接收 {name}…", "Recibiendo {name} de {device}…"],
    ["Saved {name} from {device} in Downloads.", "{device}에서 온 파일을 다운로드 폴더에 저장했습니다: {name}", "{device} からの {name} をダウンロードに保存しました。", "已将来自 {device} 的 {name} 保存到下载文件夹。", "{name} de {device} se guardó en Descargas."],
    ["Always accept files from my devices", "내 기기에서 온 파일 항상 받기", "自分のデバイスからのファイルを常に受け取る", "始终接收我的设备发来的文件", "Aceptar siempre archivos de mis dispositivos"],
    ["Saved in Downloads without asking.", "묻지 않고 다운로드 폴더에 저장합니다.", "確認せずにダウンロードに保存します。", "不再询问，直接保存到下载文件夹。", "Se guardan en Descargas sin preguntar."],
    ["Could not save {name}: {error}", "{name} 저장 실패: {error}", "{name} を保存できません: {error}", "无法保存 {name}：{error}", "No se pudo guardar {name}: {error}"],
    ["{name} was sent to {device}.", "{device}에 보냈습니다: {name}", "{name} を {device} に送りました。", "已将 {name} 发送给 {device}。", "{name} se envió a {device}."],
    ["{device} declined {name}.", "{device}에서 거절했습니다: {name}", "{device} が {name} を断りました。", "{device} 拒绝了 {name}。", "{device} rechazó {name}."],
    ["Could not send {name}: {error}", "{name} 보내기 실패: {error}", "{name} を送れません: {error}", "无法发送 {name}：{error}", "No se pudo enviar {name}: {error}"],
    ["the device does not answer (it may need a newer retail)", "기기가 응답하지 않습니다(retail 업데이트가 필요할 수 있음)", "デバイスが応答しません（retail の更新が必要かもしれません）", "设备无响应（可能需要更新 retail）", "el dispositivo no responde (quizá necesite un retail más nuevo)"],
    ["no answer", "응답 없음", "応答なし", "无应答", "sin respuesta"],
    ["the device has too many files waiting", "기기에 대기 중인 파일이 너무 많습니다", "デバイスで待機中のファイルが多すぎます", "设备上等待的文件太多", "el dispositivo tiene demasiados archivos en espera"],
    ["the file changed while it was sent", "보내는 중에 파일이 바뀌었습니다", "送信中にファイルが変更されました", "发送时文件发生了变化", "el archivo cambió durante el envío"],
    ["Compressing {name}…", "{name} 압축 중…", "{name} を圧縮中…", "正在压缩 {name}…", "Comprimiendo {name}…"],
    ["Connection lost. Trying to go on sending {name}…", "연결이 끊겨 다시 연결하는 중입니다. 연결되면 이어서 보냅니다: {name}", "接続が切れました。つながり次第 {name} の送信を続けます…", "连接已断开，正在重新连接以继续发送 {name}…", "Se perdió la conexión. Intentando seguir enviando {name}…"],
    ["the connection was lost", "연결이 끊겼습니다", "接続が切れました", "连接已断开", "se perdió la conexión"],
    ["the device stopped receiving it", "받는 쪽에서 저장을 마치지 못했습니다", "受信側で保存を完了できませんでした", "接收方未能完成保存", "el dispositivo no terminó de guardarlo"],
    ["there is not enough space on this device", "이 기기에 저장 공간이 부족합니다", "このデバイスの空き容量が足りません", "此设备的存储空间不足", "no hay espacio suficiente en este dispositivo"],
    ["the sender stopped", "보내는 쪽이 중단했습니다", "送信側が中断しました", "发送方已停止", "el remitente se detuvo"],
    ["That file is no longer offered.", "이 파일은 더 이상 받을 수 없습니다.", "このファイルはもう受け取れません。", "该文件已不再提供。", "Ese archivo ya no está disponible."],
    ["Via {name}", "{name} 경유", "{name} 経由", "经由 {name}", "Vía {name}"],
    ["Connection to {device}", "{device} 연결", "{device} への接続", "与 {device} 的连接", "Conexión con {device}"],
    ["Now going through the relay, which is slower. {reason}", "이제 더 느린 릴레이를 거칩니다. {reason}", "より遅いリレー経由になりました。{reason}", "现在经由较慢的中继。{reason}", "Ahora pasa por el relé, más lento. {reason}"],
    ["Direct again.", "다시 직접 연결되었습니다.", "直接接続に戻りました。", "已恢复直连。", "Directo otra vez."],
    ["Jitter {ms} ms · loss {pct}%", "지터 {ms} ms · 손실 {pct}%", "ジッター {ms} ms · 損失 {pct}%", "抖动 {ms} ms · 丢包 {pct}%", "Jitter {ms} ms · pérdida {pct}%"],
    ["Relay for others", "다른 기기 중계", "他のデバイスを中継", "为其他设备中继", "Retransmitir para otros"],
    ["Devices that cannot connect directly go through this one.", "직접 연결이 안 되는 기기끼리 이어 줍니다.", "直接つながらない端末がこの端末を経由します。", "无法直连的设备经由本设备连接。", "Los que no conectan directo pasan por este."],
    ["Smoother streaming", "화면 전송 중 끊김 줄이기", "画面受信中のカクつきを減らす", "减少画面传输卡顿", "Transmisión más fluida"],
    ["AirDrop and AirPlay pause during streams, and file transfers make way.", "스트리밍 중에는 AirDrop과 AirPlay를 끄고, 파일 전송이 자리를 양보합니다.", "配信中は AirDrop と AirPlay を止め、ファイル転送が譲ります。", "串流期间暂停 AirDrop 和 AirPlay，文件传输让路。", "Al transmitir, AirDrop y AirPlay se pausan y los archivos ceden el paso."],
    ["File transfers make way for streams.", "스트리밍 중에는 파일 전송이 자리를 양보합니다.", "配信中はファイル転送が譲ります。", "串流期间文件传输让路。", "Los archivos ceden el paso a la transmisión."],
    ["Upload limit", "업로드 제한", "アップロード制限", "上传限速", "Límite de subida"],
    ["Keeps games quick during downloads.", "다운로드 중에도 게임이 끊기지 않습니다.", "ダウンロード中もゲームが快適です。", "下载时游戏依然流畅。", "Juegos rápidos al descargar."],
    ["Devices elsewhere connect directly, not via the relay.", "릴레이 없이 바로 연결되기 쉬워집니다.", "他のネットワークの端末がリレーなしで直接接続します。", "其他网络的设备直接连接，不经中继。", "Otras redes conectan directo, sin el relé."],
    ["Opened with {method} · UDP {port}", "{method}로 열림 · UDP {port}", "{method} で開放 · UDP {port}", "已通过 {method} 打开 · UDP {port}", "Abierto con {method} · UDP {port}"],
    ["Refused: turn on UPnP or forward UDP {port}", "거부됨: 공유기 UPnP를 켜거나 UDP {port} 포워딩", "拒否: UPnP をオンにするか UDP {port} を転送", "被拒绝：开启 UPnP 或转发 UDP {port}", "Rechazado: activa UPnP o reenvía UDP {port}"],
    ["General", "일반", "一般", "常规", "General"],
    ["Info", "정보", "情報", "信息", "Info"],
    ["Usage", "사용량", "使用量", "用量", "Uso"],
    ["Paths", "연결 경로", "接続経路", "连接路径", "Rutas"],
    ["By device", "기기별", "デバイス別", "按设备", "Por dispositivo"],
    ["Total sent", "전체 보낸 데이터", "送信の合計", "累计发送", "Total enviado"],
    ["Total received", "전체 받은 데이터", "受信の合計", "累计接收", "Total recibido"],
    ["This connection", "이번 연결", "今回の接続", "本次连接", "Esta conexión"],
    ["Memory peak", "최대 메모리", "最大メモリ", "内存峰值", "Memoria máx."],
    ["Total connected", "전체 연결 시간", "接続時間の合計", "累计连接时长", "Tiempo total conectado"],
    ["Connected this time", "이번 연결 시간", "今回の接続時間", "本次连接时长", "Esta conexión, tiempo"],
    ["Direct {d} · Relay {r}", "직접 {d} · 릴레이 {r}", "直接 {d} · リレー {r}", "直连 {d} · 中继 {r}", "Directa {d} · Relé {r}"],
    ["Totals and each device's usage since {date}.", "전체와 기기별 사용량은 {date}부터 센 값입니다.", "合計と機器ごとの量は {date} からの値です。", "累计和各设备用量自 {date} 起计算。", "Totales y uso por dispositivo desde el {date}."],
    ["Connect to see usage and paths.", "연결하면 사용량과 경로가 보입니다.", "接続すると使用量と経路が表示されます。", "连接后显示用量和路径。", "Conéctate para ver uso y rutas."],
    ["Connecting", "연결 중", "接続中", "连接中", "Conectando"],
    ["Same local network", "같은 로컬 네트워크", "同じローカルネットワーク", "同一局域网", "Misma red local"],
    ["Directly across the internet", "인터넷으로 바로 연결", "インターネット経由で直接", "经互联网直连", "Directo por internet"],
    ["That device is offline", "상대 기기가 꺼져 있음", "相手のデバイスがオフライン", "对方设备离线", "Ese dispositivo está desconectado"],
    ["Looking for a path…", "경로를 찾는 중…", "経路を探しています…", "正在寻找路径…", "Buscando una ruta…"],
    ["Direct path went quiet, retrying", "직접 경로가 끊겨 다시 시도 중", "直接経路が途切れ、再試行中", "直连中断，正在重试", "La ruta directa calló, reintentando"],
    ["Its replies don't arrive over UDP", "상대 응답이 UDP로 오지 않음", "相手の応答が UDP で届かない", "对方的回复未经 UDP 到达", "Sus respuestas no llegan por UDP"],
    ["UDP is blocked on this network", "이 네트워크에서 UDP가 막힘", "このネットワークで UDP が遮断", "此网络屏蔽了 UDP", "UDP bloqueado en esta red"],
    ["That device has no public address", "상대 기기의 공인 주소가 없음", "相手に公開アドレスがない", "对方没有公网地址", "Ese dispositivo no tiene IP pública"],
    ["A router or firewall blocked direct UDP", "공유기나 방화벽이 막음", "ルーターかファイアウォールが UDP を遮断", "路由器或防火墙阻止了直连 UDP", "Un router o firewall bloqueó UDP directo"],
    ["Server address", "서버 주소", "サーバーアドレス", "服务器地址", "Dirección del servidor"],
    ["Restore from a backup…", "백업에서 복원…", "バックアップから復元…", "从备份恢复…", "Restaurar una copia…"],
    ["Change server", "서버 변경", "サーバーを変更", "更换服务器", "Cambiar servidor"],
    ["Key expired · ask the admin to renew it", "키 만료됨 · 관리자에게 갱신을 요청하세요", "キー期限切れ · 管理者に更新を依頼", "密钥已过期 · 请管理员续期", "Clave caducada · pide que la renueven"],
    ["Click again to log out", "한 번 더 누르면 로그아웃", "もう一度押すとログアウト", "再次点击以退出登录", "Pulsa de nuevo para salir"],
    ["Logging out…", "로그아웃하는 중…", "ログアウト中…", "正在退出登录…", "Cerrando sesión…"],
    ["Log out", "로그아웃", "ログアウト", "退出登录", "Cerrar sesión"],
    ["Invite code or server address", "초대 코드 또는 서버 주소", "招待コードまたはサーバーアドレス", "邀请码或服务器地址", "Código de invitación o dirección del servidor"],
    ["Auth key (not needed with an invite code)", "인증 키 (초대 코드면 필요 없음)", "認証キー（招待コードなら不要）", "认证密钥（使用邀请码时无需填写）", "Clave de acceso (no hace falta con invitación)"],
    ["Invite code", "초대 코드", "招待コード", "邀请码", "Código de invitación"],
    ["Auth key", "인증 키", "認証キー", "认证密钥", "Clave de acceso"],
    ["From the network's administrator. It starts with retail1.", "네트워크 관리자에게 받으세요. retail1.로 시작합니다.", "ネットワークの管理者から。retail1. で始まります。", "向网络管理员索取，以 retail1. 开头。", "Te lo da quien administra la red. Empieza por retail1."],
    ["Joining with the server's auth key instead of an invite code.", "초대 코드 대신 서버의 인증 키로 연결합니다.", "招待コードの代わりにサーバーの認証キーで参加します。", "使用服务器的认证密钥代替邀请码加入。", "Con la clave del servidor, sin código de invitación."],
    ["Device name (optional)", "기기 이름 (선택)", "デバイス名（任意）", "设备名称（可选）", "Nombre del dispositivo (opcional)"],
    ["This computer's name", "이 컴퓨터의 이름", "このコンピューターの名前", "这台电脑的名称", "Nombre de este equipo"],
    ["Paste an invite code (retail1.…) or a server address starting with https://", "초대 코드(retail1.…)나 https://로 시작하는 서버 주소를 붙여 넣으세요", "招待コード（retail1.…）または https:// で始まるサーバーアドレスを貼り付けてください", "请粘贴邀请码（retail1.…）或以 https:// 开头的服务器地址", "Pega un código de invitación (retail1.…) o una dirección que empiece por https://"],
    ["Enter the auth key from the server", "서버에서 받은 인증 키를 입력하세요", "サーバーで発行された認証キーを入力してください", "请输入服务器提供的认证密钥", "Introduce la clave de acceso del servidor"],
    ["Logged out. This device's keys were deleted.", "로그아웃했습니다. 이 기기의 키를 지웠습니다.", "ログアウトしました。このデバイスのキーを削除しました。", "已退出登录。此设备的密钥已删除。", "Sesión cerrada. Se borraron las claves de este dispositivo."],
    ["Connected to {server}", "{server}에 연결했습니다", "{server} に接続しました", "已连接到 {server}", "Conectado a {server}"],
    ["the server", "서버", "サーバー", "服务器", "el servidor"],

    // Saved servers
    ["Add server", "서버 추가", "サーバーを追加", "添加服务器", "Añadir servidor"],
    ["Done", "완료", "完了", "完成", "Listo"],
    ["Current", "현재", "現在", "当前", "Actual"],
    ["Remove from list", "목록에서 삭제", "一覧から削除", "从列表中移除", "Quitar de la lista"],
    ["Log out and remove", "로그아웃하고 삭제", "ログアウトして削除", "退出登录并移除", "Cerrar sesión y quitar"],
    ["Removed from the list.", "목록에서 삭제했습니다.", "一覧から削除しました。", "已从列表中移除。", "Quitado de la lista."],

    // Installer
    ["This installer is damaged: its invite code is unreadable.", "설치 파일이 손상됐습니다. 초대 코드를 읽을 수 없습니다.", "インストーラーが壊れています。招待コードを読み取れません。", "安装程序已损坏：无法读取邀请码。", "El instalador está dañado: no se puede leer su código de invitación."],
    ["a retail network", "retail 네트워크", "retail ネットワーク", "一个 retail 网络", "una red de retail"],
    ["the retail network \"{name}\"", "retail 네트워크 \"{name}\"", "retail ネットワーク「{name}」", "retail 网络“{name}”", "la red de retail «{name}»"],
    ["Install retail on this computer and join {network}?", "이 컴퓨터에 retail을 설치하고 {network}에 참여할까요?", "このコンピューターに retail をインストールして {network} に参加しますか？", "要在这台电脑上安装 retail 并加入{network}吗？", "¿Instalar retail en este equipo y unirse a {network}?"],
    ["This computer is connected to {current}. Leave it and switch to {network}? You can switch back in retail's settings.", "이 컴퓨터는 지금 {current}에 연결돼 있습니다. 새로 전환할 곳은 {network}입니다. retail 설정에서 언제든 다시 돌아갈 수 있습니다.", "このコンピューターは現在 {current} に接続しています。接続を解除して {network} に切り替えますか？retail の設定からいつでも戻せます。", "这台电脑当前连接到 {current}。要断开并切换到{network}吗？之后可在 retail 设置中切换回来。", "Este equipo está conectado a {current}. ¿Desconectarlo y cambiar a {network}? Puedes volver desde los ajustes de retail."],
    ["Install", "설치", "インストール", "安装", "Instalar"],
    ["Install retail {version} on this computer?", "이 컴퓨터에 retail {version} 버전을 설치할까요?", "このコンピューターに retail {version} をインストールしますか？", "要在这台电脑上安装 retail {version} 吗？", "¿Instalar retail {version} en este equipo?"],
    ["Update retail on this computer to version {version}?", "이 컴퓨터의 retail을 {version} 버전으로 업데이트할까요?", "このコンピューターの retail をバージョン {version} にアップデートしますか？", "要将这台电脑上的 retail 更新到 {version} 版吗？", "¿Actualizar retail en este equipo a la versión {version}?"],
    ["retail is updated to version {version}.", "retail을 {version} 버전으로 업데이트했습니다.", "retail をバージョン {version} にアップデートしました。", "retail 已更新到 {version} 版。", "retail se actualizó a la versión {version}."],
    ["retail was removed from this computer. Its settings and keys stay, should you install it again.", "이 컴퓨터에서 retail을 제거했습니다. 다시 설치할 때를 위해 설정과 키는 남겨 둡니다.", "このコンピューターから retail を削除しました。再インストールに備えて設定と鍵は残しています。", "已从此计算机移除 retail。设置和密钥会保留，以便再次安装。", "Se quitó retail de este equipo. Su configuración y claves se conservan por si vuelves a instalarlo."],
    ["retail is installed. Join a network from the retail icon.", "retail을 설치했습니다. retail 아이콘에서 네트워크에 참여하세요.", "retail をインストールしました。retail のアイコンからネットワークに参加してください。", "retail 已安装。请从 retail 图标加入网络。", "retail está instalado. Únete a una red desde el icono de retail."],
    ["retail is installed. Join a network with `retail up --invite <code>`, or host one with `retail server start`.", "retail을 설치했습니다. `retail up --invite <코드>`로 네트워크에 참여하거나 `retail server start`로 네트워크를 만드세요.", "retail をインストールしました。`retail up --invite <コード>` でネットワークに参加するか、`retail server start` でネットワークを作成してください。", "retail 已安装。用 `retail up --invite <邀请码>` 加入网络，或用 `retail server start` 创建网络。", "retail está instalado. Únete a una red con `retail up --invite <código>` o crea una con `retail server start`."],
    ["Switch", "전환", "切り替え", "切换", "Cambiar"],
    ["retail is installed and this computer joined {network}.", "retail을 설치했고 이 컴퓨터가 {network}에 참여했습니다.", "retail をインストールし、このコンピューターは {network} に参加しました。", "retail 已安装，这台电脑已加入{network}。", "retail está instalado y este equipo se unió a {network}."],
    ["This computer switched to {network}.", "이 컴퓨터의 네트워크를 바꿨습니다: {network}", "このコンピューターを {network} に切り替えました。", "这台电脑已切换到{network}。", "Este equipo cambió a {network}."],
    ["retail is installed, but this computer already belongs to another network ({current}). To switch, run this installer again and choose to switch.", "retail은 설치됐지만 이 컴퓨터는 이미 다른 네트워크({current})에 속해 있습니다. 전환하려면 설치 파일을 다시 실행해 전환을 선택하세요.", "retail はインストールされましたが、このコンピューターはすでに別のネットワーク（{current}）に属しています。切り替えるには、もう一度インストーラーを実行して切り替えを選んでください。", "retail 已安装，但这台电脑已属于另一个网络（{current}）。要切换，请重新运行安装程序并选择切换。", "retail está instalado, pero este equipo ya pertenece a otra red ({current}). Para cambiar, vuelve a ejecutar el instalador y elige cambiar."],
    ["retaild did not start: {error}", "retaild가 시작되지 않았습니다: {error}", "retaild が起動しませんでした: {error}", "retaild 未能启动：{error}", "retaild no se inició: {error}"],
    ["Joining failed: {error}", "참여하지 못했습니다: {error}", "参加できませんでした: {error}", "加入失败：{error}", "No se pudo unir: {error}"],

    // Server window: invites
    ["Invites", "초대", "招待", "邀请", "Invitaciones"],
    ["Multi-device", "여러 기기용", "複数デバイス用", "多设备", "Varios dispositivos"],
    ["One-time", "1회용", "1 回限り", "一次性", "Un solo uso"],
    ["One-time invite", "1회용 초대", "1 回限りの招待", "一次性邀请", "Invitación de un solo uso"],
    ["Reusable invite", "재사용 초대", "再利用できる招待", "可重复使用的邀请", "Invitación reutilizable"],
    ["Invite '{name}'", "'{name}' 초대", "招待「{name}」", "邀请“{name}”", "Invitación «{name}»"],
    ["Name", "이름", "名前", "名称", "Nombre"],
    ["e.g. Family", "예: 가족", "例: 家族", "例如：家人", "p. ej. Familia"],
    ["Expires", "만료", "有効期限", "有效期", "Caduca"],
    ["No expiry", "만료 없음", "期限なし", "不过期", "Sin caducidad"],
    ["7 days", "7일", "7 日", "7 天", "7 días"],
    ["30 days", "30일", "30 日", "30 天", "30 días"],
    ["Create", "만들기", "作成", "创建", "Crear"],
    ["One device can join once within 24 hours.", "기기 하나가 24시간 안에 한 번 참여할 수 있습니다.", "1 台のデバイスが 24 時間以内に 1 回参加できます。", "一台设备可在 24 小时内加入一次。", "Un dispositivo puede unirse una vez en 24 horas."],
    ["No invites yet. Create one to add devices.", "아직 초대가 없습니다. 초대를 만들어 기기를 추가하세요.", "まだ招待はありません。招待を作成してデバイスを追加してください。", "还没有邀请。创建一个邀请来添加设备。", "Aún no hay invitaciones. Crea una para añadir dispositivos."],
    ["{n} joined", "{n}대 참여", "{n} 台が参加", "{n} 台已加入", "{n} unidos"],
    ["Not used yet", "아직 쓰이지 않음", "未使用", "尚未使用", "Sin usar"],
    ["Never expires", "만료 없음", "期限なし", "永不过期", "No caduca"],
    ["Expired", "만료됨", "期限切れ", "已过期", "Caducada"],
    ["Expires in {n} h", "{n}시간 뒤 만료", "{n} 時間後に期限切れ", "{n} 小时后过期", "Caduca en {n} h"],
    ["Expires in {n} d", "{n}일 뒤 만료", "{n} 日後に期限切れ", "{n} 天后过期", "Caduca en {n} d"],
    ["Show code and QR", "코드·QR 보기", "コードと QR を表示", "显示代码和二维码", "Ver código y QR"],
    ["New code", "새 코드 만들기", "新しいコード", "生成新代码", "Código nuevo"],
    ["Installer for {os}", "{os}용 설치 파일 받기", "{os} 用インストーラー", "{os} 安装程序", "Instalador para {os}"],
    ["Expire", "만료", "期限切れにする", "使其过期", "Caducar"],
    ["Add phone", "휴대폰 추가", "スマホを追加", "添加手机", "Añadir teléfono"],
    ["e.g. my-iphone", "예: my-iphone", "例: my-iphone", "例如：my-iphone", "p. ej., my-iphone"],
    ["Name (English letters and digits)", "이름 (영문과 숫자)", "名前（英字と数字）", "名称（英文字母和数字）", "Nombre (letras sin acentos y números)"],
    ["iPhone and Android phones join with the free WireGuard app, through this device. They connect while it is on.", "아이폰과 안드로이드폰은 무료 WireGuard 앱으로 이 기기를 거쳐 참여합니다. 이 기기가 켜져 있는 동안 연결됩니다.", "iPhone と Android は無料の WireGuard アプリで、このデバイスを経由して参加します。このデバイスの電源が入っている間接続できます。", "iPhone 和安卓手机使用免费的 WireGuard 应用，经由本设备加入。本设备开机时即可连接。", "Los iPhone y Android se unen con la app gratuita WireGuard, a través de este dispositivo, mientras esté encendido."],
    ["Install WireGuard on the phone, tap + and scan this QR code.", "휴대폰에 WireGuard를 설치하고 +를 눌러 이 QR 코드를 찍으세요.", "スマホに WireGuard をインストールし、+ をタップしてこの QR コードをスキャンしてください。", "在手机上安装 WireGuard，点按 + 并扫描此二维码。", "Instala WireGuard en el teléfono, pulsa + y escanea este código QR."],
    ["It is shown only now, and is for one phone. A new one can be made in the device list.", "지금만 볼 수 있고 휴대폰 한 대에만 쓰세요. 기기 목록에서 새로 만들 수 있습니다.", "表示されるのは今だけで、スマホ 1 台用です。デバイス一覧から新しく作成できます。", "仅此时显示，且只供一部手机使用。可在设备列表中重新生成。", "Solo se muestra ahora y es para un teléfono. Puedes crear otro en la lista de dispositivos."],
    ["Copy settings", "설정 복사", "設定をコピー", "复制配置", "Copiar ajustes"],
    ["Settings copied. They let a device into your network, so keep them private.", "설정을 복사했습니다. 이 설정으로 네트워크에 들어올 수 있으니 다른 사람에게 보여 주지 마세요.", "設定をコピーしました。ネットワークに参加できる情報なので、他の人に見せないでください。", "已复制配置。凭此可进入您的网络，请勿泄露。", "Ajustes copiados. Dan acceso a tu red: no los compartas."],
    ["New QR", "새 QR", "新しい QR", "新二维码", "Nuevo QR"],
    ["Click again to replace the QR", "한 번 더 누르면 QR 교체", "もう一度押すと QR を交換", "再次点击以更换二维码", "Pulsa de nuevo para cambiar el QR"],
    ["New QR made. The phone's old settings no longer work.", "새 QR을 만들었습니다. 휴대폰의 이전 설정은 더 이상 쓸 수 없습니다.", "新しい QR を作成しました。スマホの以前の設定は使えなくなりました。", "已生成新二维码。手机上的旧配置已失效。", "Nuevo QR creado. Los ajustes anteriores del teléfono ya no funcionan."],
    ["To connect from other networks, have the router forward UDP port {port} to this device.", "다른 네트워크에서도 연결하려면 공유기에서 UDP {port} 포트를 이 기기로 연결해 주세요.", "他のネットワークから接続するには、ルーターで UDP ポート {port} をこのデバイスに転送してください。", "若要从其他网络连接，请在路由器上将 UDP 端口 {port} 转发到本设备。", "Para conectar desde otras redes, redirige el puerto UDP {port} del router a este dispositivo."],
    ["This device has no public address, so the phone connects only on the same Wi-Fi.", "이 기기에 공인 주소가 없어 휴대폰이 같은 Wi-Fi에 있을 때만 연결됩니다.", "このデバイスには公開アドレスがないため、同じ Wi-Fi でのみ接続できます。", "本设备没有公网地址，因此手机仅能在同一 Wi-Fi 下连接。", "Este dispositivo no tiene dirección pública: el teléfono solo conecta en la misma Wi-Fi."],
    ["Click again to replace the code", "한 번 더 누르면 코드 교체", "もう一度押すとコードを交換", "再次点击以更换代码", "Pulsa de nuevo para cambiar el código"],
    ["Remove its devices…", "이 초대의 기기 제거…", "この招待のデバイスを削除…", "移除此邀请的设备…", "Quitar sus dispositivos…"],
    ["Remove the devices of '{name}'", "'{name}' 초대로 들어온 기기 제거", "招待「{name}」のデバイスを削除", "移除通过“{name}”加入的设备", "Quitar los dispositivos de «{name}»"],
    ["The invite expires and the devices ticked here are disconnected. They need a new invite to come back.", "초대를 만료하고, 아래에서 선택한 기기의 연결을 끊습니다. 다시 들어오려면 새 초대가 필요합니다.", "招待を期限切れにし、選択したデバイスの接続を切ります。戻るには新しい招待が必要です。", "邀请将过期，下方勾选的设备会断开连接。它们需要新的邀请才能重新加入。", "La invitación caduca y los dispositivos marcados se desconectan. Necesitarán una invitación nueva para volver."],
    ["Expire and remove {n}", "만료하고 {n}대 제거", "期限切れにして {n} 台を削除", "使其过期并移除 {n} 台", "Caducar y quitar {n}"],
    ["Invite expired and its devices removed", "초대를 만료하고 기기를 제거했습니다", "招待を期限切れにし、デバイスを削除しました", "邀请已过期，设备已移除", "Invitación caducada y dispositivos quitados"],
    ["Not told of the last removal yet: {hosts}. They will be as soon as they reach the server; until then they may still talk to the removed device directly.", "아직 기기 제거 소식을 받지 못한 기기: {hosts}. 서버에 연결되면 바로 반영됩니다. 그때까지는 제거된 기기와 직접 통신할 수도 있습니다.", "削除の知らせがまだ届いていないデバイス: {hosts}。サーバーに接続するとすぐ反映されます。それまでは削除したデバイスと直接通信できる場合があります。", "尚未收到移除通知的设备：{hosts}。它们连接到服务器后会立即生效；在此之前仍可能与被移除的设备直接通信。", "Aún sin noticia de la última retirada: {hosts}. La recibirán en cuanto lleguen al servidor; hasta entonces pueden hablar directamente con el dispositivo quitado."],
    ["Click again to expire", "한 번 더 누르면 만료", "もう一度押すと期限切れ", "再次点击以使其过期", "Pulsa de nuevo para caducar"],
    ["New code made. The old code and the installers that contain it no longer work.", "새 코드를 만들었습니다. 이전 코드와 그 코드가 든 설치 파일은 더 이상 쓸 수 없습니다.", "新しいコードを作成しました。以前のコードとそれを含むインストーラーは使えなくなりました。", "已生成新代码。旧代码和包含它的安装程序已失效。", "Código nuevo creado. El anterior y los instaladores que lo contienen ya no funcionan."],
    ["An invite with this name exists: its code was replaced, and the old one no longer works.", "같은 이름의 초대가 있어 코드를 새로 만들었습니다. 이전 코드는 더 이상 쓸 수 없습니다.", "同じ名前の招待があったため、コードを作り直しました。以前のコードは使えなくなりました。", "已存在同名邀请：其代码已被替换，旧代码已失效。", "Ya existía una invitación con ese nombre: su código se reemplazó y el anterior ya no funciona."],
    ["Preparing the installer… The first one for another system is fetched from GitHub and takes a while.", "설치 파일을 만드는 중입니다… 다른 OS용은 처음 한 번 GitHub에서 받아 오느라 시간이 걸립니다.", "インストーラーを準備中です… 別のシステム用は初回だけ GitHub から取得するため時間がかかります。", "正在准备安装程序… 其他系统的版本首次需从 GitHub 获取，需要一些时间。", "Preparando el instalador… El primero para otro sistema se descarga de GitHub y tarda un poco."],
    ["Saved {file} in {dir}. Send it to the person joining; running it is all they do.", "{dir}에 {file} 파일을 저장했습니다. 받은 사람은 실행만 하면 참여합니다.", "{dir} に {file} を保存しました。参加する人に送れば、実行するだけで参加できます。", "已将 {file} 保存到 {dir}。发给要加入的人，对方只需运行即可。", "{file} guardado en {dir}. Envíalo a quien se una: solo tiene que ejecutarlo."],
    ["Show in folder", "폴더에서 보기", "フォルダーで表示", "在文件夹中显示", "Mostrar en la carpeta"],

    // Groups of devices
    ["Files", "파일", "ファイル", "文件", "Archivos"],
    ["Exit nodes", "출구 노드", "出口ノード", "出口节点", "Nodos de salida"],
    ["There is a group with this name already.", "같은 이름의 그룹이 이미 있습니다.", "同じ名前のグループがすでにあります。", "已有同名群组。", "Ya hay un grupo con ese nombre."],
    ["Choose another name: up to 40 characters, no commas, not only digits.", "다른 이름을 입력하세요. 40자까지 쓸 수 있고, 쉼표가 있거나 숫자만으로 된 이름은 쓸 수 없습니다.", "別の名前を入力してください。40 文字まで、カンマや数字だけの名前は使えません。", "请输入其他名称：最多 40 个字符，不能含逗号，也不能全是数字。", "Elige otro nombre: hasta 40 caracteres, sin comas y no solo cifras."],
    ["Devices that joined with it before keep their groups.", "이미 이 초대로 참여한 기기의 그룹은 그대로입니다.", "すでにこの招待で参加したデバイスのグループは変わりません。", "已通过此邀请加入的设备，其群组保持不变。", "Los dispositivos que ya entraron con ella conservan sus grupos."],
    ["Save", "저장", "保存", "保存", "Guardar"],
    ["My devices", "내 기기", "自分のデバイス", "我的设备", "Mis dispositivos"],
    ["Guests", "손님", "ゲスト", "访客", "Invitados"],
    ["Groups", "그룹", "グループ", "群组", "Grupos"],
    ["Group", "그룹", "グループ", "群组", "Grupo"],
    ["No group", "그룹 없음", "グループなし", "无群组", "Sin grupo"],
    ["New group", "새 그룹", "新しいグループ", "新建群组", "Grupo nuevo"],
    ["Edit group", "그룹 편집", "グループを編集", "编辑群组", "Editar grupo"],
    ["Delete group", "그룹 삭제", "グループを削除", "删除群组", "Eliminar grupo"],
    ["Click again to delete", "한 번 더 누르면 삭제", "もう一度押すと削除", "再次点击以删除", "Pulsa de nuevo para eliminar"],
    ["Change groups…", "그룹 변경…", "グループを変更…", "更改群组…", "Cambiar grupos…"],
    ["Groups of '{name}'", "'{name}'의 그룹", "「{name}」のグループ", "“{name}”的群组", "Grupos de «{name}»"],
    ["e.g. Game friends", "예: 게임 친구", "例: ゲーム仲間", "例如：游戏好友", "p. ej. Amigos de juego"],
    ["Devices that join go in", "참여하는 기기의 그룹", "参加するデバイスのグループ", "加入的设备所属群组", "Los dispositivos entrarán en"],
    ["Choose at least one group.", "그룹을 하나 이상 선택하세요.", "グループを 1 つ以上選んでください。", "请至少选择一个群组。", "Elige al menos un grupo."],
    ["'My devices' has full access: every device, sending files, opening terminals, exit nodes. Choose it only for devices you use yourself.", "'내 기기'는 모든 권한을 가집니다. 모든 기기에 연결하고, 파일을 보내고, 터미널을 열고, 출구 노드를 쓸 수 있습니다. 직접 쓰는 기기일 때만 선택하세요.", "「自分のデバイス」はすべての権限を持ちます。すべてのデバイスへの接続、ファイルの送信、ターミナルや出口ノードの利用ができます。自分で使うデバイスにだけ選んでください。", "“我的设备”拥有全部权限：可连接所有设备、发送文件、打开终端、使用出口节点。请仅为自己使用的设备选择。", "«Mis dispositivos» tiene acceso total: todos los dispositivos, envío de archivos, terminales y nodos de salida. Elígelo solo para los que usas tú."],
    ["Devices in this group can't connect to others yet. Choose which ones they may reach with 'Manage on the web'.", "이 그룹의 기기는 아직 다른 기기에 연결할 수 없습니다. '웹에서 관리'에서 연결할 수 있는 기기를 정하세요.", "このグループのデバイスはまだ他のデバイスに接続できません。「Web で管理」で接続できるデバイスを選んでください。", "此群组的设备尚不能连接其他设备。请通过“在网页中管理”选择可以连接的设备。", "Los dispositivos de este grupo aún no pueden conectarse a otros. Elige a cuáles en «Gestionar en la web»."],
    ["Devices in this group can't connect to others yet. Choose which ones they may reach under Groups.", "이 그룹의 기기는 아직 다른 기기에 연결할 수 없습니다. '그룹'에서 연결할 수 있는 기기를 정하세요.", "このグループのデバイスはまだ他のデバイスに接続できません。「グループ」で接続できるデバイスを選んでください。", "此群组的设备尚不能连接其他设备。请在“群组”中选择可以连接的设备。", "Los dispositivos de este grupo aún no pueden conectarse a otros. Elige a cuáles en Grupos."],
    ["Access rules are on: a connection also needs a rule that allows it, whatever the groups say.", "접근 규칙이 켜져 있습니다. 그룹이 허용해도 규칙에 맞는 연결만 됩니다.", "アクセスルールが有効です。グループで許可されていても、ルールに合う接続だけができます。", "访问规则已启用：即使群组允许，也只有符合规则的连接才能建立。", "Las reglas de acceso están activas: además del grupo, hace falta una regla que permita la conexión."],
    ["Permissions", "권한", "権限", "权限", "Permisos"],
    ["The same devices", "위와 같은 기기", "上と同じデバイス", "与上面相同的设备", "Los mismos dispositivos"],
    ["Connects to", "연결할 수 있는 기기", "接続できるデバイス", "可连接的设备", "Se conecta a"],
    ["Sends files to", "파일을 보낼 수 있는 기기", "ファイルを送れるデバイス", "可发送文件的设备", "Envía archivos a"],
    ["Opens terminals on", "터미널을 열 수 있는 기기", "ターミナルを開けるデバイス", "可打开终端的设备", "Abre terminales en"],
    ["Uses the internet through", "출구 노드로 쓸 수 있는 기기", "出口ノードに使えるデバイス", "可用作出口节点的设备", "Usa internet a través de"],
    ["Reaches the networks", "연결할 수 있는 네트워크", "接続できるネットワーク", "可连接的网络", "Llega a las redes"],
    ["This includes the networks behind those devices: {networks}", "이 기기들 뒤에 있는 네트워크에도 연결할 수 있습니다: {networks}", "これらのデバイスの先にあるネットワークにも接続できます: {networks}", "也可连接这些设备背后的网络：{networks}", "Incluye las redes que hay tras esos dispositivos: {networks}"],
    ["It joined with the invite '{name}', which still adds devices to {groups}. To keep it out, change that invite's groups too, or expire it.", "이 기기가 참여할 때 쓴 '{name}' 초대는 지금도 기기를 {groups} 그룹에 추가합니다. 다시 들어오지 못하게 하려면 그 초대의 그룹도 바꾸거나 만료하세요.", "このデバイスが参加に使った招待「{name}」は、今もデバイスを {groups} に追加します。戻れないようにするには、その招待のグループも変更するか、期限切れにしてください。", "此设备加入时使用的邀请“{name}”仍会将设备加入 {groups}。如不想让它回来，请同时更改该邀请的群组，或使其过期。", "Entró con la invitación «{name}», que sigue añadiendo dispositivos a {groups}. Para que no vuelva, cambia también los grupos de esa invitación o cadúcala."],
    ["It was deleted in the meantime.", "그 사이에 삭제되었습니다.", "その間に削除されました。", "它已被删除。", "Se ha eliminado mientras tanto."],
    ["{device} uses the WireGuard app, which can't receive files.", "{device}에서 쓰는 WireGuard 앱은 파일을 받을 수 없습니다.", "{device} は WireGuard アプリを使っているため、ファイルを受け取れません。", "{device} 使用 WireGuard 应用，无法接收文件。", "{device} usa la app WireGuard, que no puede recibir archivos."],
    ["The network's groups don't allow sending files to {device}.", "{device}에 파일을 보낼 권한이 없습니다. 네트워크의 그룹 설정에서 허용할 수 있습니다.", "ネットワークのグループ設定により、{device} にはファイルを送れません。", "网络的群组设置不允许向 {device} 发送文件。", "Los grupos de la red no permiten enviar archivos a {device}."],
    ["Every device", "모든 기기", "すべてのデバイス", "所有设备", "Todos los dispositivos"],
    ["devices in {group}", "{group} 그룹의 기기", "{group} のデバイス", "{group} 中的设备", "los de {group}"],
    ["from {groups}", "{groups} 그룹에서 허용", "{groups} で許可", "由 {groups} 允许", "por {groups}"],
    ["Every device, later ones too", "모든 기기 (나중에 추가되는 기기 포함)", "すべてのデバイス（後から追加されるものも含む）", "所有设备（包括以后加入的）", "Todos los dispositivos, también los futuros"],
    ["Devices of these groups", "다음 그룹의 기기", "次のグループのデバイス", "这些群组的设备", "Los dispositivos de estos grupos"],
    ["These devices", "다음 기기", "次のデバイス", "这些设备", "Estos dispositivos"],
    ["May send files", "파일 보내기 허용", "ファイルの送信を許可", "允许发送文件", "Puede enviar archivos"],
    ["Whoever gets a file still decides whether to accept it.", "파일을 받을지는 받는 쪽에서 정합니다.", "ファイルを受け取るかどうかは受信側が決めます。", "是否接收文件仍由接收方决定。", "Quien recibe el archivo decide si lo acepta."],
    ["Open terminals (SSH)", "터미널 열기 (SSH)", "ターミナルを開く（SSH）", "打开终端（SSH）", "Abrir terminales (SSH)"],
    ["The receiving device still decides.", "열게 할지는 받는 기기에서 정합니다.", "許可するかどうかは受信側が決めます。", "是否允许仍由接收方决定。", "El dispositivo que recibe la petición decide."],
    ["May use exit nodes", "출구 노드 사용 허용", "出口ノードの利用を許可", "允许使用出口节点", "Puede usar nodos de salida"],
    ["Uses the internet through those of the devices above that are exit nodes.", "위 기기 중 출구 노드인 기기를 거쳐 인터넷을 씁니다.", "上のデバイスのうち、出口ノードのものを経由してインターネットを使います。", "通过上述设备中的出口节点访问互联网。", "Usa internet a través de los dispositivos de arriba que sean nodos de salida."],
    ["Every permission, always. This group can't be changed.", "항상 모든 권한을 가집니다. 이 그룹은 바꿀 수 없습니다.", "常にすべての権限を持ちます。このグループは変更できません。", "始终拥有全部权限。此群组无法更改。", "Siempre tiene todos los permisos. Este grupo no se puede cambiar."],
    ["A device can be in several groups and may do everything any of them allows.", "기기는 여러 그룹에 들어갈 수 있고, 그중 하나라도 허용하면 할 수 있습니다.", "デバイスは複数のグループに入れられ、どれか 1 つでも許可していれば利用できます。", "设备可以属于多个群组，只要其中一个允许即可。", "Un dispositivo puede estar en varios grupos y hacer todo lo que permita cualquiera de ellos."],
    ["In no group, a device can only answer others.", "그룹이 없으면 다른 기기가 연결해 올 때 응답만 할 수 있습니다.", "グループがないデバイスは、他のデバイスからの接続に応答することしかできません。", "不在任何群组中的设备只能响应其他设备。", "Sin grupo, un dispositivo solo puede responder a otros."],
    ["Devices in it lose what it allows.", "이 그룹의 기기는 그룹이 허용하던 권한을 잃습니다.", "このグループのデバイスは、許可されていた権限を失います。", "其中的设备将失去它所允许的权限。", "Sus dispositivos perderán lo que permite."],
    ["The invite '{name}' adds devices to this group only. Expire it or change its groups first.", "'{name}' 초대가 이 그룹으로만 기기를 추가합니다. 먼저 초대를 만료하거나 그룹을 바꾸세요.", "招待「{name}」はこのグループにだけデバイスを追加します。先に招待を期限切れにするか、グループを変更してください。", "邀请“{name}”只把设备加入此群组。请先使其过期或更改其群组。", "La invitación «{name}» solo añade dispositivos a este grupo. Cadúcala o cambia sus grupos antes."],

    // Updates
    ["Update", "업데이트", "アップデート", "更新", "Actualizar"],
    ["Update now", "지금 업데이트", "今すぐアップデート", "立即更新", "Actualizar ahora"],
    ["Check now", "지금 확인", "今すぐ確認", "立即检查", "Comprobar ahora"],
    ["retail {version} is available", "retail {version} 버전이 나왔습니다", "retail {version} が利用できます", "retail {version} 已发布", "retail {version} está disponible"],
    ["Installing retail {version}…", "retail {version} 설치 중…", "retail {version} をインストール中…", "正在安装 retail {version}…", "Instalando retail {version}…"],
    ["retail restarts when it is done.", "끝나면 retail이 다시 시작됩니다.", "完了すると retail が再起動します。", "完成后 retail 会重新启动。", "retail se reinicia al terminar."],
    ["You have {version}.", "지금 버전은 {version}입니다.", "現在のバージョンは {version} です。", "当前版本为 {version}。", "Tienes la {version}."],
    ["Could not check for updates", "업데이트를 확인하지 못했습니다", "アップデートを確認できませんでした", "无法检查更新", "No se pudo buscar actualizaciones"],
    ["Up to date", "최신 버전입니다", "最新です", "已是最新", "Actualizado"],
    ["You have the newest version, {version}.", "최신 버전({version})입니다.", "最新バージョン {version} を使用しています。", "你使用的是最新版本 {version}。", "Tienes la versión más reciente, {version}."],
    ["Updates", "업데이트 확인", "アップデートの確認", "检查更新", "Actualizaciones"],
    ["Not checked yet.", "아직 확인하지 않았습니다.", "まだ確認していません。", "尚未检查。", "Aún no comprobado."],
    ["Connects on its own", "알아서 연결됩니다", "自動で接続します", "自动连接", "Se conecta solo"],
    ["Keeps your devices connected from startup", "켜는 순간부터 기기들을 연결해 둡니다", "起動した瞬間からデバイスをつなぎます", "开机即保持设备连接", "Conecta tus dispositivos desde el arranque"],
    ["Everything from one icon", "아이콘 하나로 관리", "アイコンひとつで管理", "一个图标即可管理", "Todo desde un icono"],
    ["Status, devices and settings, by the clock or in the menu bar", "시계 옆이나 메뉴 막대에서 상태, 기기, 설정을 봅니다", "時計の横やメニューバーから状態、デバイス、設定を確認", "在时钟旁或菜单栏查看状态、设备和设置", "Estado, dispositivos y ajustes junto al reloj o en la barra de menús"],
    ["Asks for permission once", "권한을 한 번 묻습니다", "権限を一度だけ確認します", "只需授权一次", "Pide permiso una vez"],
    ["Needed to add the network device and the service.", "네트워크 장치와 서비스를 추가하려면 필요합니다.", "ネットワークデバイスとサービスの追加に必要です。", "添加网络设备和服务时需要。", "Hace falta para añadir el dispositivo de red y el servicio."],
    ["Administrator permission", "관리자 권한 확인", "管理者権限の確認", "管理员权限确认", "Permiso de administrador"],
    ["Copying the programs", "프로그램 복사", "プログラムのコピー", "复制程序", "Copiando los programas"],
    ["Starting the background service", "백그라운드 서비스 시작", "バックグラウンドサービスの起動", "启动后台服务", "Iniciando el servicio en segundo plano"],
    ["Joining the network", "네트워크 참여", "ネットワークに参加", "加入网络", "Uniéndose a la red"],
    ["Getting the newest version", "최신 버전 받기", "最新バージョンの取得", "获取最新版本", "Obteniendo la versión más reciente"],
    ["A newer version is out. This can take a few minutes. Keep this window open.", "새 버전이 나와 있어 받는 중입니다. 몇 분 걸릴 수 있으니 이 창은 열어 두세요.", "新しいバージョンを取得しています。数分かかることがあります。このウィンドウは開いたままにしてください。", "已有新版本，正在获取。可能需要几分钟，请保持此窗口打开。", "Hay una versión más reciente. Puede tardar unos minutos. Deja esta ventana abierta."],
    ["This takes a few seconds. Keep this window open.", "몇 초면 끝납니다. 이 창은 열어 두세요.", "数秒で終わります。このウィンドウは開いたままにしてください。", "只需几秒钟。请保持此窗口打开。", "Tarda unos segundos. Deja esta ventana abierta."],
    ["Updates are not available here", "이 시스템은 업데이트를 지원하지 않습니다", "このシステムではアップデートできません", "此系统不支持更新", "Las actualizaciones no están disponibles aquí"],
    ["There are no official builds for this system.", "이 시스템용 공식 빌드가 없습니다.", "このシステム向けの公式ビルドはありません。", "此系统没有官方构建版本。", "No hay compilaciones oficiales para este sistema."],
    ["Install updates automatically", "자동으로 업데이트", "自動でアップデート", "自动安装更新", "Instalar actualizaciones automáticamente"],
    ["Otherwise retail lets you know when one is out.", "끄면 새 버전이 나올 때 알려 드립니다.", "オフの場合は新しいバージョンが出たらお知らせします。", "关闭时，有新版本会提醒你。", "Si no, retail te avisa cuando salga una."],

    // Server window
    ["My network", "내 네트워크", "マイネットワーク", "我的网络", "Mi red"],
    ["Open a network", "네트워크 열기", "ネットワークを開く", "开启网络", "Abrir una red"],
    ["Checking…", "확인하는 중…", "確認中…", "正在检查…", "Comprobando…"],
    ["Run the server for your own network on this device. Other devices join with an invite code or QR code; retail opens the ports on your router automatically where it can.",
     "이 기기에서 나만의 네트워크 서버를 엽니다. 다른 기기는 초대 코드나 QR 코드로 참여하고, 공유기 포트는 가능하면 retail이 자동으로 엽니다.",
     "このデバイスで自分専用のネットワークのサーバーを開きます。他のデバイスは招待コードまたは QR コードで参加し、ルーターのポートは可能なら retail が自動で開放します。",
     "在本设备上运行你自己的网络服务器。其他设备通过邀请码或二维码加入；retail 会尽可能自动打开路由器端口。",
     "Ejecuta en este dispositivo el servidor de tu propia red. Los demás se unen con un código de invitación o QR; retail abre los puertos del router automáticamente cuando puede."],
    ["This device is connected to {other}. Opening a server moves it to the new network; {other} stays in the server list in Settings.", "이 기기는 지금 {other}에 연결돼 있습니다. 서버를 열면 새 네트워크로 옮겨지고, 이전 서버는 설정의 서버 목록에 남습니다.", "このデバイスは現在 {other} に接続されています。サーバーを開くと新しいネットワークに移り、{other} は設定のサーバー一覧に残ります。", "此设备当前连接到 {other}。开启服务器后将转到新网络，{other} 会保留在设置的服务器列表中。", "Este dispositivo está conectado a {other}. Al abrir un servidor pasará a la nueva red; {other} queda en la lista de servidores de los ajustes."],
    ["Opening…", "여는 중…", "開いています…", "正在开启…", "Abriendo…"],
    ["Open server", "서버 열기", "サーバーを開く", "开启服务器", "Abrir servidor"],
    ["Address", "주소", "アドレス", "地址", "Dirección"],
    ["Not reachable from other networks", "다른 네트워크에서는 접속할 수 없음", "他のネットワークからは接続できません", "其他网络无法访问", "No accesible desde otras redes"],
    ["This network", "이 네트워크", "このネットワーク", "本地网络", "Esta red"],
    ["Router ports", "공유기 포트", "ルーターのポート", "路由器端口", "Puertos del router"],
    ["Opened with {method} (TCP {tcp}, UDP {udp})", "{method}로 열림 (TCP {tcp}, UDP {udp})", "{method} で開放 (TCP {tcp}, UDP {udp})", "已通过 {method} 打开 (TCP {tcp}, UDP {udp})", "Abiertos con {method} (TCP {tcp}, UDP {udp})"],
    ["Could not open automatically", "자동으로 열지 못함", "自動で開放できませんでした", "无法自动打开", "No se pudieron abrir automáticamente"],
    ["On · looks like {site}", "켜짐 · {site}처럼 보임", "オン · {site} のように見えます", "开启 · 伪装为 {site}", "Activado · parece {site}"],
    ["Helper node", "보조 노드", "補助ノード", "辅助节点", "Nodo auxiliar"],
    ["Internet tunnel", "인터넷 터널", "インターネットトンネル", "互联网隧道", "Túnel de internet"],
    ["Off · through Cloudflare, from any network", "꺼짐 · 켜면 어디서나 Cloudflare로 접속", "オフ · オンにするとどこからでも Cloudflare 経由で接続", "关闭 · 经由 Cloudflare，任何网络均可访问", "Desactivado · a través de Cloudflare, desde cualquier red"],
    ["Through the internet tunnel", "인터넷 터널로 접속", "インターネットトンネル経由", "通过互联网隧道", "A través del túnel de internet"],

    ["Turn on", "켜기", "オンにする", "开启", "Activar"],
    ["Turn off", "끄기", "オフにする", "关闭", "Desactivar"],
    ["Or turn on the internet tunnel above: devices then reach this server through Cloudflare from any network.",
     "또는 위의 인터넷 터널을 켜세요. 그러면 기기들이 어느 네트워크에서나 Cloudflare를 거쳐 이 서버에 접속합니다.",
     "または上のインターネットトンネルをオンにしてください。デバイスはどのネットワークからも Cloudflare 経由でこのサーバーに接続できます。",
     "或者开启上方的互联网隧道：设备即可在任何网络中经由 Cloudflare 访问此服务器。",
     "O activa arriba el túnel de internet: los dispositivos llegarán a este servidor a través de Cloudflare desde cualquier red."],
    ["Invite devices", "기기 초대", "デバイスを招待", "邀请设备", "Invitar dispositivos"],
    ["Create invite", "초대 만들기", "招待を作成", "创建邀请", "Crear invitación"],
    ["Scan it or copy the code", "찍거나 코드를 복사하세요", "スキャンするかコードをコピー", "扫码或复制代码", "Escanéalo o copia el código"],
    ["Paste it into retail settings on the other device to join.", "상대 기기의 retail 설정에 붙여 넣으면 참여합니다.", "相手のデバイスの retail 設定に貼り付けると参加します。", "粘贴到对方设备的 retail 设置中即可加入。", "Pégalo en los ajustes de retail del otro dispositivo."],
    ["One-time · expires in {hours} h", "1회용 · {hours}시간 뒤 만료", "1 回限り · {hours} 時間後に期限切れ", "一次性 · {hours} 小时后过期", "Un solo uso · caduca en {hours} h"],
    ["Copied", "복사됨", "コピーしました", "已复制", "Copiado"],
    ["Can't copy", "복사할 수 없음", "コピーできません", "无法复制", "No se puede copiar"],
    ["Copy invite code", "초대 코드 복사", "招待コードをコピー", "复制邀请码", "Copiar código"],
    ["Full error", "오류 원문", "エラーの原文", "错误原文", "Error completo"],
    ["Show full error", "오류 원문 보기", "エラーの原文を表示", "查看错误原文", "Ver error completo"],
    ["Hide full error", "오류 원문 접기", "エラーの原文を隠す", "收起错误原文", "Ocultar error completo"],
    ["Copy code", "코드 복사", "コードをコピー", "复制代码", "Copiar código"],
    ["New invite", "새 초대", "新しい招待", "新邀请", "Nueva invitación"],
    ["No devices yet. Create an invite to add one.", "아직 기기가 없습니다. 초대를 만들어 추가하세요.", "まだデバイスがありません。招待を作成して追加してください。", "还没有设备。创建邀请来添加设备。", "Aún no hay dispositivos. Crea una invitación."],
    ["Click again to remove", "한 번 더 눌러 제거", "もう一度押して削除", "再次点击以移除", "Pulsa de nuevo para quitar"],
    ["Remove", "제거", "削除", "移除", "Quitar"],
    ["Click again to close the server", "한 번 더 누르면 서버 닫기", "もう一度押すとサーバーを閉じます", "再次点击以关闭服务器", "Pulsa de nuevo para cerrar"],
    ["No device can join until you open it again.", "다시 열 때까지 기기가 참여할 수 없습니다.", "再び開くまで、デバイスは参加できません。", "重新开启之前，设备无法加入。", "Ningún dispositivo podrá unirse hasta que lo abras de nuevo."],
    ["Or turn on the internet tunnel: devices then reach this server through Cloudflare from any network.",
     "또는 인터넷 터널을 켜세요. 그러면 기기들이 어느 네트워크에서나 Cloudflare를 거쳐 이 서버에 접속합니다.",
     "またはインターネットトンネルをオンにしてください。デバイスはどのネットワークからも Cloudflare 経由でこのサーバーに接続できます。",
     "或者开启互联网隧道：设备即可在任何网络中经由 Cloudflare 访问此服务器。",
     "O activa el túnel de internet: los dispositivos llegarán a este servidor a través de Cloudflare desde cualquier red."],
    ["Status", "상태", "状態", "状态", "Estado"],
    ["Close server", "서버 닫기", "サーバーを閉じる", "关闭服务器", "Cerrar servidor"],
    ["Manage on the web", "웹에서 관리", "Web で管理", "在网页中管理", "Gestionar en la web"],
    ["Invite code copied.", "초대 코드를 복사했습니다.", "招待コードをコピーしました。", "邀请码已复制。", "Código de invitación copiado."],
    ["The router's external address ({router_ip}) is private (CGNAT), so devices on other networks can't reach this server directly. Pick a device they can reach and choose \"Use as helper node\" in its ⋯ menu. Devices on the same network can join as they are.",
     "공유기의 외부 주소({router_ip})가 사설 주소(CGNAT)라 다른 네트워크의 기기는 이 서버에 바로 접속할 수 없습니다. 인터넷에서 접속할 수 있는 기기 하나를 골라 ⋯ 메뉴에서 \"보조 노드로 쓰기\"를 선택하세요. 같은 네트워크의 기기는 그대로 참여할 수 있습니다.",
     "ルーターの外部アドレス（{router_ip}）はプライベートアドレス（CGNAT）のため、他のネットワークのデバイスはこのサーバーに直接接続できません。インターネットから到達できるデバイスを選び、⋯ メニューで「補助ノードとして使う」を選んでください。同じネットワークのデバイスはそのまま参加できます。",
     "路由器的外部地址（{router_ip}）是私有地址（CGNAT），其他网络中的设备无法直接访问此服务器。请选一台能从互联网访问的设备，在其 ⋯ 菜单中选择“用作辅助节点”；同一网络中的设备可以直接加入。",
     "La dirección externa del router ({router_ip}) es privada (CGNAT), así que los dispositivos de otras redes no llegan a este servidor directamente. Elige un dispositivo al que sí lleguen y pulsa «Usar como nodo auxiliar» en su menú ⋯; los de la misma red pueden unirse tal cual."],
    ["The router did not open ports automatically. For devices on other networks to connect, forward TCP {tcp} and UDP {udp} to this computer on the router, or set a domain.",
     "공유기가 포트를 자동으로 열지 않았습니다. 다른 네트워크의 기기가 접속하려면 공유기에서 TCP {tcp}와 UDP {udp}를 이 컴퓨터로 포트포워딩하거나 도메인을 지정하세요.",
     "ルーターがポートを自動で開放しませんでした。他のネットワークのデバイスから接続するには、ルーターで TCP {tcp} と UDP {udp} をこのコンピューターに転送するか、ドメインを設定してください。",
     "路由器未自动打开端口。要让其他网络中的设备连接，请在路由器上将 TCP {tcp} 和 UDP {udp} 转发到这台电脑，或设置域名。",
     "El router no abrió los puertos automáticamente. Para que se conecten dispositivos de otras redes, redirige TCP {tcp} y UDP {udp} a este equipo en el router o configura un dominio."],
    ["Never connected", "접속 기록 없음", "接続履歴なし", "从未连接", "Nunca conectado"],
    ["Seen just now", "방금 접속", "たった今接続", "刚刚在线", "Visto ahora mismo"],
    ["Seen {n} min ago", "{n}분 전 접속", "{n} 分前に接続", "{n} 分钟前在线", "Visto hace {n} min"],
    ["Seen {n} h ago", "{n}시간 전 접속", "{n} 時間前に接続", "{n} 小时前在线", "Visto hace {n} h"],
    ["Seen {n} d ago", "{n}일 전 접속", "{n} 日前に接続", "{n} 天前在线", "Visto hace {n} d"],

    // Another VPN on the same addresses
    ["another VPN", "다른 VPN", "別の VPN", "其他 VPN", "otra VPN"],
    ["The main app is not installed yet", "메인 앱이 아직 설치되지 않았습니다", "メインアプリはまだインストールされていません", "主应用尚未安装", "La aplicación principal aún no está instalada"],
    ["After an update from an older version it is added within a few minutes. If it is not, run the retail installer again.", "옛 버전에서 업데이트한 직후라면 몇 분 안에 자동으로 추가됩니다. 그래도 없으면 retail 설치 파일을 다시 실행해 주세요.", "古いバージョンからの更新後は、数分以内に自動で追加されます。追加されない場合は、retail のインストーラーをもう一度実行してください。", "从旧版本更新后，它会在几分钟内自动添加。如果没有，请重新运行 retail 安装程序。", "Tras actualizar desde una versión antigua se añade en unos minutos. Si no aparece, vuelve a ejecutar el instalador de retail."],
    ["The main app could not open", "메인 앱을 열지 못했습니다", "メインアプリを開けませんでした", "无法打开主应用", "No se pudo abrir la aplicación principal"],
    ["Its window needs a working graphics driver. Updating the driver usually helps. Until then you can use this small window.", "메인 앱의 창에는 정상 작동하는 그래픽 드라이버가 필요합니다. 보통 드라이버를 업데이트하면 해결됩니다. 그전까지는 이 작은 창을 쓰실 수 있습니다.", "メインアプリのウィンドウには、正常に動作するグラフィックドライバーが必要です。多くの場合、ドライバーを更新すると解決します。それまではこの小さなウィンドウをお使いください。", "主应用的窗口需要正常工作的显卡驱动程序。更新驱动程序通常可以解决。在此之前，您可以使用这个小窗口。", "Su ventana necesita un controlador gráfico que funcione. Actualizarlo suele resolverlo. Mientras tanto puedes usar esta ventana pequeña."],
    ["Some devices may be unreachable", "일부 기기에 연결되지 않을 수 있습니다", "一部デバイスに接続できない可能性", "部分设备可能无法连接", "Algunos dispositivos podrían fallar"],
    ["Try pausing {program}.", "{program} 연결을 잠시 꺼 보세요.", "{program} の接続を一時的にオフにしてみてください。", "请尝试暂时断开 {program}。", "Prueba a pausar {program}."],
    ["retail shares its addresses with {program}. Pausing {program} while you use retail should help.", "{program}에서 retail과 같은 주소를 사용하고 있습니다. retail을 쓰는 동안 {program} 연결을 잠시 꺼 보세요.", "{program} が retail と同じアドレスを使用しています。retail の使用中は {program} の接続を一時的にオフにしてみてください。", "{program} 与 retail 使用了相同的地址。使用 retail 时，请尝试暂时断开 {program}。", "retail comparte direcciones con {program}. Prueba a pausar {program} mientras usas retail."],

    // Errors from retaild, by their English wording
    ["The invite code or auth key is wrong, already used, or expired.", "초대 코드나 인증 키가 잘못됐거나, 이미 쓰였거나, 만료됐습니다.", "招待コードまたは認証キーが間違っているか、使用済みか、期限切れです。", "邀请码或认证密钥错误、已被使用或已过期。", "El código de invitación o la clave no es válido, ya se usó o caducó."],
    ["Too many attempts. Try again in a minute.", "시도가 너무 많습니다. 1분 뒤에 다시 해 보세요.", "試行回数が多すぎます。1 分後にもう一度お試しください。", "尝试次数过多。请一分钟后再试。", "Demasiados intentos. Vuelve a intentarlo en un minuto."],
    ["This is not a retail invite code. Paste a code that starts with retail1.", "retail 초대 코드가 아닙니다. retail1.로 시작하는 코드를 붙여 넣으세요.", "retail の招待コードではありません。retail1. で始まるコードを貼り付けてください。", "这不是 retail 邀请码。请粘贴以 retail1. 开头的代码。", "No es un código de invitación de retail. Pega uno que empiece por retail1."],
    ["The invite code is damaged. Copy and paste it again.", "초대 코드가 손상됐습니다. 다시 복사해 붙여 넣으세요.", "招待コードが壊れています。もう一度コピーして貼り付けてください。", "邀请码已损坏。请重新复制并粘贴。", "El código de invitación está dañado. Cópialo y pégalo de nuevo."],
    ["Only part of the invite code came through. Copy and paste it again.", "초대 코드가 일부만 들어왔습니다. 다시 복사해 붙여 넣으세요.", "招待コードの一部しか入力されていません。もう一度コピーして貼り付けてください。", "邀请码不完整。请重新复制并粘贴。", "Solo llegó parte del código. Cópialo y pégalo de nuevo."],
    ["Could not reach the server. Check the server address and your network.", "서버에 연결하지 못했습니다. 서버 주소와 네트워크를 확인하세요.", "サーバーに接続できませんでした。サーバーのアドレスとネットワークを確認してください。", "无法连接到服务器。请检查服务器地址和网络。", "No se pudo conectar con el servidor. Comprueba la dirección y tu red."],
    ["Permission denied. Run as administrator (on Linux, join the retail group).", "권한이 없습니다. 관리자 권한으로 실행하세요(Linux는 retail 그룹).", "権限がありません。管理者として実行してください（Linux では retail グループ）。", "没有权限。请以管理员身份运行（Linux 上需加入 retail 组）。", "Permiso denegado. Ejecuta como administrador (en Linux, únete al grupo retail)."],
    // The installer window
    ["Network", "네트워크", "ネットワーク", "网络", "Red"],
    ["Install retail", "retail 설치", "retail をインストール", "安装 retail", "Instalar retail"],
    ["retail connects your devices into one private network, wherever they are.", "retail은 어디에 있든 내 기기들을 하나의 사설 네트워크로 연결합니다.", "retail は、どこにあってもあなたのデバイスを 1 つのプライベートネットワークにつなぎます。", "retail 将你的设备连接成一个私有网络，无论它们在哪里。", "retail conecta tus dispositivos en una red privada, estén donde estén."],
    ["Update retail", "retail 업데이트", "retail をアップデート", "更新 retail", "Actualizar retail"],
    ["This updates retail on this computer to version {version}. Your network and settings stay.", "이 컴퓨터의 retail을 {version} 버전으로 업데이트합니다. 네트워크와 설정은 그대로 유지됩니다.", "このコンピューターの retail をバージョン {version} にアップデートします。ネットワークと設定はそのまま残ります。", "将这台电脑上的 retail 更新到 {version} 版。网络和设置保持不变。", "Esto actualiza retail en este equipo a la versión {version}. Tu red y tus ajustes se mantienen."],
    ["Join {network}", "{network}에 참여", "{network} に参加", "加入{network}", "Unirse a {network}"],
    ["This installs retail and connects this computer to {network}.", "retail을 설치하고 이 컴퓨터를 {network}에 연결합니다.", "retail をインストールし、このコンピューターを {network} に接続します。", "安装 retail 并将这台电脑连接到{network}。", "Esto instala retail y conecta este equipo a {network}."],
    ["Install and join", "설치하고 참여", "インストールして参加", "安装并加入", "Instalar y unirse"],
    ["Switch networks", "네트워크 전환", "ネットワークを切り替え", "切换网络", "Cambiar de red"],
    ["Status, devices and settings, from an icon", "아이콘 하나로 상태, 기기, 설정 관리", "アイコンから状態、デバイス、設定を確認", "通过图标查看状态、设备和设置", "Estado, dispositivos y ajustes desde un icono"],
    ["Version {version} · {dir}", "버전 {version} · {dir}", "バージョン {version} · {dir}", "版本 {version} · {dir}", "Versión {version} · {dir}"],
    ["Join a network", "네트워크 참여", "ネットワークに参加", "加入网络", "Unirse a una red"],
    ["Paste the invite code you got from the network's administrator. You can also skip this and join later from retail's icon.", "네트워크 관리자에게 받은 초대 코드를 붙여 넣으세요. 건너뛰고 나중에 retail 아이콘에서 참여해도 됩니다.", "ネットワークの管理者から受け取った招待コードを貼り付けてください。スキップして、あとで retail のアイコンから参加することもできます。", "粘贴从网络管理员处获得的邀请码。也可以跳过，稍后从 retail 图标加入。", "Pega el código de invitación que te dio el administrador de la red. También puedes omitirlo y unirte más tarde desde el icono de retail."],
    ["Codes start with retail1. A server's installer joins on its own.", "코드는 retail1로 시작합니다. 서버에서 받은 설치 파일은 알아서 참여합니다.", "コードは retail1 で始まります。サーバーのインストーラーは自動で参加します。", "邀请码以 retail1 开头。服务器提供的安装程序会自动加入。", "Los códigos empiezan por retail1. El instalador de un servidor se une solo."],
    ["Invite code (retail1…)", "초대 코드 (retail1…)", "招待コード (retail1…)", "邀请码 (retail1…)", "Código de invitación (retail1…)"],
    ["Skip", "건너뛰기", "スキップ", "跳过", "Omitir"],
    ["Join", "참여", "参加", "加入", "Unirse"],
    ["Updating retail…", "retail 업데이트 중…", "retail をアップデート中…", "正在更新 retail…", "Actualizando retail…"],
    ["Switching…", "전환 중…", "切り替え中…", "正在切换…", "Cambiando…"],
    ["Installing retail…", "retail 설치 중…", "retail をインストール中…", "正在安装 retail…", "Instalando retail…"],
    ["Allow retail to make changes when Windows asks, and keep this window open.", "Windows가 물으면 retail이 변경하도록 허용하고, 이 창은 열어 두세요.", "Windows に確認されたら retail による変更を許可し、このウィンドウは開いたままにしてください。", "Windows 询问时请允许 retail 进行更改，并保持此窗口打开。", "Permite que retail haga cambios cuando Windows lo pida y deja esta ventana abierta."],
    ["Enter your password when macOS asks, and keep this window open.", "macOS가 물으면 암호를 입력하고, 이 창은 열어 두세요.", "macOS に求められたらパスワードを入力し、このウィンドウは開いたままにしてください。", "macOS 要求时请输入密码，并保持此窗口打开。", "Escribe tu contraseña cuando macOS la pida y deja esta ventana abierta."],
    ["Enter your password when asked, and keep this window open.", "암호를 물으면 입력하고, 이 창은 열어 두세요.", "パスワードを求められたら入力し、このウィンドウは開いたままにしてください。", "要求时请输入密码，并保持此窗口打开。", "Escribe tu contraseña cuando se pida y deja esta ventana abierta."],
    ["retail is updated", "retail을 업데이트했습니다", "retail をアップデートしました", "retail 已更新", "retail está actualizado"],
    ["This computer runs retail {version}.", "이 컴퓨터에 retail {version} 버전이 설치되어 있습니다.", "このコンピューターは retail {version} になりました。", "这台电脑现在运行 retail {version}。", "Este equipo usa retail {version}."],
    ["You're connected", "연결됐습니다", "接続しました", "已连接", "Estás conectado"],
    ["retail is installed", "retail을 설치했습니다", "retail をインストールしました", "retail 已安装", "retail está instalado"],
    ["This computer stays in its network.", "이 컴퓨터는 지금 네트워크에 그대로 있습니다.", "このコンピューターは今のネットワークにそのまま参加しています。", "这台电脑仍在原来的网络中。", "Este equipo sigue en su red."],
    ["Join a network whenever you're ready, from retail's icon.", "준비되면 언제든 retail 아이콘에서 네트워크에 참여하세요.", "準備ができたら、いつでも retail のアイコンからネットワークに参加できます。", "准备好后，随时可以从 retail 图标加入网络。", "Únete a una red cuando quieras desde el icono de retail."],
    ["retail lives in the corner of the taskbar, by the clock (it may be under ^). Click it to connect, see your devices or open settings.", "retail은 작업 표시줄 오른쪽, 시계 옆에 있습니다(^ 아래에 숨어 있을 수 있습니다). 클릭하면 연결하거나 기기를 보거나 설정을 열 수 있습니다.", "retail はタスクバーの時計の横にあります（^ の中に隠れていることがあります）。クリックすると接続、デバイスの確認、設定ができます。", "retail 位于任务栏角落的时钟旁（可能收在 ^ 里）。点击即可连接、查看设备或打开设置。", "retail está en la esquina de la barra de tareas, junto al reloj (puede estar bajo ^). Haz clic para conectarte, ver tus dispositivos o abrir los ajustes."],
    ["retail lives in the menu bar at the top right. Click it to connect, see your devices or open settings.", "retail은 화면 위 오른쪽 메뉴 막대에 있습니다. 클릭하면 연결하거나 기기를 보거나 설정을 열 수 있습니다.", "retail は画面右上のメニューバーにあります。クリックすると接続、デバイスの確認、設定ができます。", "retail 位于屏幕右上角的菜单栏中。点击即可连接、查看设备或打开设置。", "retail está en la barra de menús, arriba a la derecha. Haz clic para conectarte, ver tus dispositivos o abrir los ajustes."],
    ["retail lives in your desktop's tray or top bar. Click it to connect, see your devices or open settings.", "retail은 데스크톱의 트레이나 상단 막대에 있습니다. 클릭하면 연결하거나 기기를 보거나 설정을 열 수 있습니다.", "retail はデスクトップのトレイまたは上部バーにあります。クリックすると接続、デバイスの確認、設定ができます。", "retail 位于桌面的托盘或顶部栏中。点击即可连接、查看设备或打开设置。", "retail está en la bandeja o la barra superior del escritorio. Haz clic para conectarte, ver tus dispositivos o abrir los ajustes."],
    ["The installation didn't finish", "설치를 마치지 못했습니다", "インストールを完了できませんでした", "安装未完成", "La instalación no terminó"],
    ["This is what went wrong. You can try again.", "아래가 문제의 원인입니다. 다시 시도할 수 있습니다.", "原因は次のとおりです。もう一度試せます。", "以下是出错原因。你可以重试。", "Esto es lo que falló. Puedes intentarlo de nuevo."],
    ["Close", "닫기", "閉じる", "关闭", "Cerrar"],
    ["Try again", "다시 시도", "再試行", "重试", "Reintentar"],
    ["The installation stopped (code {code}).", "설치가 중단됐습니다(코드 {code}).", "インストールが中断しました（コード {code}）。", "安装已中止（代码 {code}）。", "La instalación se detuvo (código {code})."],
    ["The server is not running.", "서버가 꺼져 있습니다.", "サーバーが停止しています。", "服务器未运行。", "El servidor no está en marcha."],
    ["Relay unavailable", "릴레이 끊김", "リレー不通", "中继不可用", "Relé no disponible"],
    ["Can't reach the server", "서버에 연결할 수 없습니다", "サーバーに接続できません", "无法连接服务器", "No se puede conectar con el servidor"],
    ["No answer from the server", "서버가 응답하지 않습니다", "サーバーから応答がありません", "服务器没有响应", "El servidor no responde"],
    ["The network may block it, or the server is off", "네트워크가 막고 있거나 서버가 꺼져 있습니다", "通信が遮断されたか、サーバーが停止中です", "可能被网络拦截，或服务器已关闭", "Puede bloquearlo la red, o está apagado"],
    ["The server refused the connection", "서버가 연결을 거부했습니다", "サーバーが接続を拒否しました", "服务器拒绝了连接", "El servidor rechazó la conexión"],
    ["Is retail running on the server's computer?", "서버 컴퓨터에서 retail이 실행 중인지 확인하세요", "サーバー側で retail が動いているか確認を", "请确认服务器电脑上的 retail 正在运行", "¿Está retail en marcha en el servidor?"],
    ["The connection was cut on the way", "연결이 도중에 끊겼습니다", "接続が途中で切断されました", "连接在途中被切断", "La conexión se cortó por el camino"],
    ["A firewall may have cut it, or the server's address changed", "방화벽이 끊었거나 서버 주소가 바뀌었을 수 있습니다", "ファイアウォールの遮断か、サーバーのアドレス変更かもしれません", "可能被防火墙切断，或服务器地址已变更", "Pudo cortarla un firewall, o cambió la dirección del servidor"],
    ["Could not look up the server's name", "서버 이름을 찾지 못했습니다", "サーバー名を解決できませんでした", "无法解析服务器名称", "No se pudo resolver el nombre del servidor"],
    ["Check this device's internet connection", "이 기기의 인터넷 연결을 확인하세요", "この端末のインターネット接続を確認してください", "请检查此设备的网络连接", "Revisa la conexión a internet de este equipo"],
    ["No route to the server", "서버로 가는 경로가 없습니다", "サーバーへの経路がありません", "没有通往服务器的路由", "No hay ruta hasta el servidor"],
    ["Check that this device is online", "이 기기가 네트워크에 연결되어 있는지 확인하세요", "この端末がネットに接続しているか確認してください", "请确认此设备已联网", "Comprueba que este equipo esté conectado"],
    ["Something answered in the server's place", "서버가 아닌 다른 곳이 대신 응답했습니다", "サーバー以外のものが応答しました", "回应的不是服务器", "Respondió algo que no es el servidor"],
    ["A filtering proxy or a Wi-Fi sign-in page", "보안 프록시나 Wi-Fi 로그인 페이지일 수 있습니다", "フィルタ用プロキシや Wi-Fi のログイン画面など", "可能是过滤代理或 Wi-Fi 登录页面", "Un proxy de filtrado o un portal Wi-Fi"],
    ["The server turned this device away", "서버가 이 기기를 거부했습니다", "サーバーがこの端末を拒否しました", "服务器拒绝了此设备", "El servidor rechazó este equipo"],
    ["Ask the administrator for a new invite", "관리자에게 새 초대 코드를 받으세요", "管理者に新しい招待コードをもらってください", "请向管理员索取新的邀请码", "Pide una invitación nueva al administrador"],
    ["The network's proxy wants a sign-in", "네트워크의 프록시가 로그인을 요구합니다", "ネットワークのプロキシがサインインを求めています", "网络代理要求登录", "El proxy de la red pide iniciar sesión"],
    ["Set one with retail set --proxy", "retail set --proxy로 설정하세요", "retail set --proxy で設定してください", "用 retail set --proxy 设置", "Configúralo con retail set --proxy"],
    ["The server answered with an error", "서버가 오류로 응답했습니다", "サーバーがエラーを返しました", "服务器返回了错误", "El servidor respondió con un error"],
    ["It may be starting up; retail keeps trying", "시작하는 중일 수 있습니다. 계속 다시 시도합니다", "起動中かもしれません。再試行を続けます", "服务器可能正在启动，retail 会继续重试", "Puede estar arrancando; retail sigue intentándolo"],
    // Terminals (SSH)
    ["Open terminal", "터미널 열기", "ターミナルを開く", "打开终端", "Abrir terminal"],
    ["Terminal request (SSH)", "터미널 요청 (SSH)", "ターミナルの要求（SSH）", "终端请求（SSH）", "Solicitud de terminal (SSH)"],
    ["Terminal open (SSH)", "터미널 열림 (SSH)", "ターミナルが開きました（SSH）", "终端已打开（SSH）", "Terminal abierto (SSH)"],
    ["{device} wants to open a terminal on this computer.", "{device}에서 이 컴퓨터의 터미널을 열려고 합니다.", "{device} がこのコンピューターのターミナルを開こうとしています。", "{device} 想在这台电脑上打开终端。", "{device} quiere abrir un terminal en este equipo."],
    ["{device} ({place})", "{device}({place})", "{device}（{place}）", "{device}（{place}）", "{device} ({place})"],
    ["same network", "같은 네트워크", "同じネットワーク", "同一网络", "misma red"],
    ["another network", "외부 네트워크", "外部ネットワーク", "外部网络", "otra red"],
    ["through a relay", "릴레이 경유", "リレー経由", "经中继", "por un relé"],
    ["Once allowed, it is not asked about again, as one of your devices.", "내 기기이므로 이번에 허용하면 다음부터는 묻지 않습니다.", "自分のデバイスなので、一度許可すると次回からは確認しません。", "它是您的设备，允许后不会再次询问。", "Como es uno de tus dispositivos, si lo permites no se volverá a preguntar."],
    ["Allow it only if the code on {device} is the same:", "{device} 화면에 보이는 코드가 같을 때만 허용하세요.", "{device} の画面のコードが同じ場合だけ許可してください。", "仅当 {device} 上显示的确认码相同时才允许：", "Permítelo solo si el código en {device} es el mismo:"],
    ["{device} wants to open a terminal here, but shows no code to compare, so it cannot be allowed. Update retail on that device first.", "{device}에서 이 컴퓨터의 터미널을 열려고 하지만, 비교할 코드를 보내지 않아 허용할 수 없습니다. 그 기기의 retail을 먼저 업데이트하세요.", "{device} がこのコンピューターのターミナルを開こうとしていますが、比較するコードが届かないため許可できません。先にそのデバイスの retail を更新してください。", "{device} 想在此电脑上打开终端，但没有可供比对的确认码，因此无法允许。请先更新该设备上的 retail。", "{device} quiere abrir un terminal aquí, pero no muestra ningún código que comparar, así que no se puede permitir. Actualiza antes retail en ese dispositivo."],
    ["{name} should show the same code: {code}", "{name} 화면에 이 코드가 보이면 거기서 허용하세요: {code}", "{name} に同じコードが表示されたら、そこで許可してください: {code}", "如果 {name} 上显示相同的确认码，请在那里允许：{code}", "{name} debe mostrar el mismo código: {code}"],
    ["Remove from this list", "목록에서 지우기", "リストから削除", "从列表中移除", "Quitar de la lista"],
    ["Nothing was changed: it was not confirmed.", "확인하지 않아서 바뀐 것이 없습니다.", "確認されなかったため、何も変更していません。", "未确认，因此没有任何更改。", "No se ha cambiado nada: no se confirmó."],
    ["It could not be changed. In a terminal opened as administrator, \"retail ssh-access on\" says why.", "바꾸지 못했습니다. 관리자 권한으로 연 터미널에서 retail ssh-access on을 실행하면 이유를 볼 수 있습니다.", "変更できませんでした。管理者として開いたターミナルで retail ssh-access on を実行すると理由がわかります。", "无法更改。在以管理员身份打开的终端中运行 retail ssh-access on 可查看原因。", "No se pudo cambiar. En un terminal abierto como administrador, «retail ssh-access on» dice por qué."],
    ["{device} wants to open a terminal here. It has the name of a device you allowed or blocked before, but is a different one. Allow it only if you set it up anew.", "{device}에서 이 컴퓨터의 터미널을 열려고 합니다. 전에 허용하거나 차단한 기기와 이름은 같지만 다른 기기입니다. 그 기기를 새로 설정했을 때만 허용하세요.", "{device} がこのコンピューターのターミナルを開こうとしています。以前に許可またはブロックしたデバイスと同じ名前ですが、別のデバイスです。設定し直した場合だけ許可してください。", "{device} 想在这台电脑上打开终端。它与您以前允许或屏蔽的设备同名，但不是同一台。仅在您重新设置过该设备时才允许。", "{device} quiere abrir un terminal aquí. Se llama como un dispositivo que permitiste o bloqueaste antes, pero es otro. Permítelo solo si lo has vuelto a configurar."],
    ["It is not one of your own devices.", "내 기기가 아닙니다.", "自分のデバイスではありません。", "它不是您自己的设备。", "No es uno de tus dispositivos."],
    ["{device} opened a terminal on this computer.", "{device}에서 이 컴퓨터의 터미널을 열었습니다.", "{device} がこのコンピューターのターミナルを開きました。", "{device} 在这台电脑上打开了终端。", "{device} abrió un terminal en este equipo."],
    ["Terminal closed (SSH)", "터미널 닫힘 (SSH)", "ターミナルが閉じました（SSH）", "终端已关闭（SSH）", "Terminal cerrado (SSH)"],
    ["{device} had a terminal open on this computer. It is closed now.", "{device}에서 이 컴퓨터의 터미널을 열었다가 닫았습니다.", "{device} がこのコンピューターのターミナルを開き、もう閉じました。", "{device} 曾在这台电脑上打开终端，现已关闭。", "{device} tuvo un terminal abierto en este equipo. Ya está cerrado."],
    ["Not the same device as before", "전과 다른 기기", "以前とは別のデバイス", "与之前不是同一设备", "No es el mismo dispositivo"],
    ["{device} has the name or address of a device you had before, but is a different one. Allow it only if you set it up anew.", "{device}: 전에 쓰던 기기와 이름이나 주소가 같지만, 다른 기기입니다. 직접 새로 설정했을 때만 허용하세요.", "{device}: 以前のデバイスと名前またはアドレスが同じですが、別のデバイスです。自分で設定し直した場合だけ許可してください。", "{device}：名称或地址与之前的设备相同，但不是同一台设备。仅在您重新设置过它时才允许。", "{device} tiene el nombre o la dirección de un dispositivo anterior, pero es otro. Permítelo solo si lo configuraste de nuevo."],
    ["Server changes", "서버 변경", "サーバーの変更", "服务器更改", "Cambios del servidor"],
    ["This holds only once you allow it.", "허용하기 전에는 적용되지 않습니다.", "許可するまで適用されません。", "允许之前不会生效。", "No se aplica hasta que lo permitas."],
    ["Refused", "허용하지 않음", "許可しなかったもの", "已拒绝", "Rechazados"],
    ["View", "보기", "表示", "查看", "Ver"],
    ["Changed by the server", "서버가 바꾼 설정", "サーバーによる変更", "服务器更改的设置", "Cambiado por el servidor"],
    ["{device} wants to lead this device's connections to {net}. Allow it only if you set that up.", "앞으로 {net} 대역은 {device} 기기를 거쳐 연결하려고 합니다. 직접 설정했을 때만 허용하세요.", "{net} への接続を {device} 経由にしようとしています。自分で設定した場合だけ許可してください。", "到 {net} 的连接将经由 {device}。仅在您自己设置过时才允许。", "{device} quiere llevar las conexiones de este dispositivo a {net}. Permítelo solo si lo has configurado tú."],
    ["The server wants this device to pass on the network's connections and to open ports on the router. Allow it only if you chose that.", "서버가 이 기기를 중계 기기로 쓰고 공유기 포트를 열려고 합니다. 직접 설정했을 때만 허용하세요.", "サーバーがこのデバイスを中継に使い、ルーターのポートを開こうとしています。自分で設定した場合だけ許可してください。", "服务器想让此设备转发网络的连接，并在路由器上打开端口。仅在您自己设置过时才允许。", "El servidor quiere que este dispositivo retransmita las conexiones de la red y abra puertos en el router. Permítelo solo si lo has elegido tú."],
    ["Waiting for you to allow them: {names}", "허용을 기다리는 변경이 있습니다: {names}", "許可を待っているデバイス: {names}", "等待您允许的设备：{names}", "Esperan a que los permitas: {names}"],
    ["Not allowed yet", "허용 대기 중", "許可待ち", "等待允许", "Sin permitir aún"],
    ["Allow", "허용", "許可", "允许", "Permitir"],
    ["Always allow", "항상 허용", "常に許可", "始终允许", "Permitir siempre"],
    ["Don't allow", "허용 안 함", "許可しない", "不允许", "No permitir"],
    ["Block", "차단", "ブロック", "屏蔽", "Bloquear"],
    ["Ask again next time", "다음에 다시 묻기", "次回また確認する", "下次再询问", "Volver a preguntar"],
    ["Allowed", "허용됨", "許可済み", "已允许", "Permitido"],
    ["Allowed as one of my devices", "내 기기로 허용됨", "自分のデバイスとして許可済み", "已作为我的设备允许", "Permitido como uno de los míos"],
    ["Asked about the next time", "다음에 물음", "次回は確認", "下次会询问", "Se preguntará la próxima vez"],
    ["Blocked", "차단됨", "ブロック中", "已屏蔽", "Bloqueado"],
    ["last used {time}", "마지막 사용 {time}", "最終使用 {time}", "上次使用 {time}", "último uso {time}"],
    ["Open for {time}", "열린 지 {time}", "開いてから {time}", "已打开 {time}", "Abierto hace {time}"],
    ["Receive terminals (SSH)", "SSH 받기", "SSH を受け付ける", "接受终端连接（SSH）", "Recibir terminales (SSH)"],
    ["Other devices can then ask for one here.", "켜면 다른 기기가 이 컴퓨터의 터미널을 요청할 수 있습니다.", "他のデバイスがターミナルを要求できます。", "开启后，其他设备可以请求在此打开终端。", "Otros dispositivos podrán pedir uno aquí."],
    ["They open as {account}. New devices are asked about.", "{account} 계정으로 열립니다. 새 기기는 먼저 묻습니다.", "{account} で開きます。新しいものは確認します。", "以 {account} 身份打开。新设备会先询问。", "Se abren como {account}. Se pregunta por los nuevos."],
    ["Install the package openssh-server first.", "먼저 openssh-server 패키지를 설치하세요.", "先に openssh-server パッケージを入れてください。", "请先安装 openssh-server 软件包。", "Instala antes el paquete openssh-server."],
    ["Sign in to this computer again first, then this works.", "이 컴퓨터에 다시 로그인한 뒤에 사용할 수 있습니다.", "このコンピュータにログインし直すと使えます。", "请先重新登录此电脑，然后即可使用。", "Cierra la sesión de este equipo y vuelve a entrar; después funcionará."],
    ["Run this once in a terminal, then turn it on again: sudo retaild service register", "터미널에서 sudo retaild service register를 한 번 실행한 다음 다시 켜 주세요.", "ターミナルで sudo retaild service register を一度実行してから、もう一度オンにしてください。", "请在终端运行一次 sudo retaild service register，然后重新打开。", "Ejecuta una vez en un terminal sudo retaild service register y vuelve a activarlo."],
    ["This needs systemd.", "systemd가 있어야 합니다.", "systemd が必要です。", "需要 systemd。", "Hace falta systemd."],
    ["Always allow SSH from my devices", "내 기기의 SSH 요청 항상 허용", "自分のデバイスの SSH を常に許可", "始终允许我的设备使用 SSH", "Permitir siempre SSH de mis equipos"],
    ["Each is asked about only the first time.", "기기마다 처음 한 번만 묻습니다.", "デバイスごとに最初の1回だけ確認します。", "每台设备只在第一次询问。", "Solo se pregunta la primera vez por cada uno."],
    ["Each is asked about on this computer the first time, and not after that. What the network's server says is not enough to let one in.", "기기마다 처음 한 번만 이 컴퓨터에서 묻고, 그다음부터는 바로 열립니다. 서버가 내 기기라고 알려도, 여기서 허용하기 전에는 열리지 않습니다.", "デバイスごとに最初の1回だけこのコンピューターで確認し、その後は確認なしで開きます。サーバーが自分のデバイスだと伝えても、ここで許可するまでは開きません。", "每台设备第一次会在这台电脑上询问，之后直接打开。即使服务器说它是您的设备，在此允许之前也不会打开。", "La primera vez se pregunta por cada uno en este equipo, y después ya no. Que el servidor diga que es tuyo no basta para dejarlo entrar."],
    ["Open terminals", "열린 터미널", "開いているターミナル", "已打开的终端", "Terminales abiertos"],
    ["No device has asked yet.", "아직 요청한 기기가 없습니다.", "まだ要求したデバイスはありません。", "还没有设备请求过。", "Ningún dispositivo lo ha pedido aún."],
    ["The terminal did not open", "터미널을 열지 못했습니다", "ターミナルを開けませんでした", "无法打开终端", "No se abrió el terminal"],
    ["The retail command is missing. Run the installer again.", "retail 명령이 없습니다. 설치 프로그램을 다시 실행하세요.", "retail コマンドがありません。インストーラーをもう一度実行してください。", "缺少 retail 命令。请重新运行安装程序。", "Falta el comando retail. Ejecuta de nuevo el instalador."],
    ["No terminal program was found.", "터미널 프로그램을 찾지 못했습니다.", "ターミナルアプリが見つかりません。", "未找到终端程序。", "No se encontró ningún programa de terminal."],
    ["SSH is off on this computer. Turn it on first.", "이 컴퓨터의 SSH 받기가 꺼져 있습니다. 먼저 켜 주세요.", "このコンピュータの SSH はオフです。先にオンにしてください。", "此电脑的 SSH 已关闭。请先开启。", "SSH está desactivado en este equipo. Actívalo primero."],
    ["That request is over.", "이미 끝난 요청입니다.", "その要求はもう終わっています。", "该请求已结束。", "Esa solicitud ya terminó."],
    ["Something was turned off or blocked just now. Try again.", "방금 다른 곳에서 끄거나 차단했습니다. 다시 시도해 주세요.", "たった今、別の操作でオフまたはブロックされました。もう一度お試しください。", "刚才有其他操作将其关闭或屏蔽。请重试。", "Algo se acaba de desactivar o bloquear. Inténtalo de nuevo."],
    ["This holds now, but could not be saved. After a restart SSH is off. Is the disk full?", "지금은 적용됐지만 저장하지 못했습니다. 다시 시작하면 SSH가 꺼집니다. 디스크가 가득 찼는지 확인해 주세요.", "今は有効ですが、保存できませんでした。再起動すると SSH はオフになります。ディスクがいっぱいでないか確認してください。", "目前已生效，但未能保存。重启后 SSH 将关闭。请检查磁盘是否已满。", "Ya está en vigor, pero no se pudo guardar. Tras reiniciar, SSH estará desactivado. ¿Está lleno el disco?"],
    ["This holds now, but could not be saved. After a restart it is as before. Is the disk full?", "지금은 적용됐지만 저장하지 못했습니다. 다시 시작하면 이전 설정으로 돌아갑니다. 디스크가 가득 찼는지 확인해 주세요.", "今は有効ですが、保存できませんでした。再起動すると元の設定に戻ります。ディスクがいっぱいでないか確認してください。", "目前已生效，但未能保存。重启后将恢复原来的设置。请检查磁盘是否已满。", "Ya está en vigor, pero no se pudo guardar. Tras reiniciar, volverá a estar como antes. ¿Está lleno el disco?"],
    ["Terminals open in another account, and only that account can allow this.", "터미널이 다른 계정으로 열리므로 그 계정에서만 허용할 수 있습니다.", "ターミナルは別のアカウントで開くため、そのアカウントだけが許可できます。", "终端以另一个账户打开，只有该账户可以允许。", "Los terminales se abren en otra cuenta y solo ella puede permitirlo."],
    ["Terminals open in another account now. Turn that off first.", "지금은 다른 계정으로 열립니다. 먼저 그 계정에서 꺼 주세요.", "現在は別のアカウントで開きます。先にオフにしてください。", "目前以另一个账户打开。请先将其关闭。", "Ahora se abren en otra cuenta. Desactívalo antes."],
    ["Waiting for someone to allow this on {name} (Ctrl+C to stop)…", "{name}에서 허용하기를 기다리는 중입니다 (그만두려면 Ctrl+C)…", "{name} での許可を待っています（中止は Ctrl+C）…", "正在等待 {name} 上的允许（按 Ctrl+C 停止）…", "Esperando a que lo permitan en {name} (Ctrl+C para parar)…"],
    ["This network's groups or access rules do not let this device open terminals on {name}.", "이 네트워크의 그룹이나 접근 규칙이 이 기기에서 {name}의 터미널을 여는 것을 허용하지 않습니다.", "このネットワークのグループかアクセスルールで、このデバイスから {name} のターミナルを開くことは許可されていません。", "此网络的群组或访问规则不允许本设备在 {name} 上打开终端。", "Los grupos o las reglas de acceso de esta red no permiten que este dispositivo abra terminales en {name}."],
    ["{name} is not the same device as last time. That is expected if you set it up anew. If you did not, another device may be posing as it.", "{name}: 지난번과 다른 기기입니다. 그 기기를 새로 설정했다면 정상입니다. 그런 적이 없다면 다른 기기가 그 이름을 쓰고 있을 수 있습니다.", "{name} は前回と別のデバイスです。設定し直したのなら正常です。覚えがなければ、別のデバイスがなりすましている可能性があります。", "{name} 与上次不是同一台设备。如果您重新设置过它，这是正常的。如果没有，可能有其他设备在冒充它。", "{name} no es el mismo dispositivo que la última vez. Es normal si lo configuraste de nuevo. Si no, otro dispositivo podría estar haciéndose pasar por él."],
    ["Open the terminal anyway? (y/n)", "그래도 터미널을 열까요? (y/n)", "それでも開きますか？ (y/n)", "仍要打开终端吗？(y/n)", "¿Abrir el terminal de todos modos? (y/n)"],
    ["{name} does not receive terminals. Turn on SSH in the settings of retail there.", "{name}에서 SSH 받기가 꺼져 있습니다. 그 기기의 retail 설정에서 켜 주세요.", "{name} は SSH を受け付けていません。そのデバイスの retail の設定でオンにしてください。", "{name} 未接受终端连接。请在该设备的 retail 设置中打开 SSH。", "{name} no recibe terminales. Activa SSH en los ajustes de retail de ese equipo."],
    ["{name} does not answer. Check that it is on, with SSH turned on in the settings of retail there.", "{name}에서 응답이 없습니다. 기기가 켜져 있고 그 기기의 retail 설정에서 SSH 받기가 켜져 있는지 확인하세요.", "{name} から応答がありません。電源と、そのデバイスの retail の設定で SSH がオンか確認してください。", "{name} 没有响应。请确认它已开机，并已在其 retail 设置中打开 SSH。", "{name} no responde. Comprueba que esté encendido y con SSH activado en los ajustes de retail."],
    ["{name} did not allow it.", "{name}에서 허용하지 않았습니다.", "{name} で許可されませんでした。", "{name} 未允许。", "{name} no lo permitió."],
    ["{name} has too many terminals or requests open.", "{name}에 열린 터미널이나 요청이 너무 많습니다.", "{name} で開いているターミナルか要求が多すぎます。", "{name} 上打开的终端或请求过多。", "{name} tiene demasiados terminales o solicitudes abiertos."],
    ["{name} could not start its SSH server. The log of retail there says why.", "{name}에서 SSH 서버를 시작하지 못했습니다. 그 기기의 retail 로그에 이유가 있습니다.", "{name} で SSH サーバーを起動できませんでした。理由はそのデバイスの retail のログにあります。", "{name} 无法启动 SSH 服务器。原因见该设备上的 retail 日志。", "{name} no pudo iniciar su servidor SSH. El registro de retail de ese equipo dice por qué."],
    ["Press Enter to close this window.", "Enter를 누르면 창이 닫힙니다.", "Enter キーでこのウィンドウを閉じます。", "按 Enter 关闭此窗口。", "Pulsa Intro para cerrar esta ventana."],
    ["Can manage", "관리 허용", "管理可", "可管理", "Puede gestionar"],
    ["Routes {nets}", "라우팅 {nets}", "ルーティング {nets}", "路由 {nets}", "Enruta {nets}"],
    ["Key expired", "키 만료됨", "キー期限切れ", "密钥已过期", "Clave caducada"],
    ["Key expires in {n} h", "키 {n}시간 뒤 만료", "キーは {n} 時間後に期限切れ", "密钥 {n} 小时后过期", "La clave caduca en {n} h"],
    ["Key expires in {n} d", "키 {n}일 뒤 만료", "キーは {n} 日後に期限切れ", "密钥 {n} 天后过期", "La clave caduca en {n} d"],
    ["Everyone", "모든 기기", "すべてのデバイス", "所有设备", "Todos"],
    ["Key renewed", "키를 갱신했습니다", "キーを更新しました", "密钥已续期", "Clave renovada"],
    ["Routes approved", "라우팅을 승인했습니다", "ルーティングを承認しました", "已批准路由", "Rutas aprobadas"],
    ["Device removed", "기기를 제거했습니다", "デバイスを削除しました", "设备已移除", "Dispositivo quitado"],
    ["Edit tags…", "태그 편집…", "タグを編集…", "编辑标签…", "Editar etiquetas…"],
    ["Tags saved", "태그를 저장했습니다", "タグを保存しました", "标签已保存", "Etiquetas guardadas"],
    ["Approve routes", "라우팅 승인", "ルーティングを承認", "批准路由", "Aprobar rutas"],
    ["Stop routing its networks", "라우팅 승인 취소", "ルーティングの承認を取り消す", "取消路由批准", "Dejar de enrutar sus redes"],
    ["Renew key", "키 갱신", "キーを更新", "续期密钥", "Renovar clave"],
    ["Key never expires", "키 만료 안 함", "キーを無期限に", "密钥永不过期", "La clave no caduca"],
    ["Key expires as set for the network", "네트워크 설정대로 키 만료", "ネットワークの設定どおりに期限切れ", "按网络设置让密钥过期", "La clave caduca según la red"],
    ["Stop allowing management", "관리 허용 끄기", "管理の許可をやめる", "取消管理权限", "Dejar de permitir la gestión"],
    ["Allow managing from this device", "이 기기에서 관리 허용", "このデバイスからの管理を許可", "允许从此设备管理", "Permitir gestionar desde este dispositivo"],
    ["Management turned off", "관리 허용을 껐습니다", "管理の許可をやめました", "已取消管理权限", "Gestión desactivada"],
    ["Allowed to manage, but none of its groups lets it connect to {host}.", "관리를 허용했지만, {host}에 연결할 수 있는 그룹에 들어 있지 않습니다.", "管理は許可されていますが、{host} に接続できるグループに入っていません。", "已允许管理，但它所在的群组都不允许连接 {host}。", "Puede gestionar, pero ninguno de sus grupos le permite conectarse a {host}."],
    ["Use as helper node", "보조 노드로 쓰기", "補助ノードとして使う", "用作辅助节点", "Usar como nodo auxiliar"],
    ["Stop using as helper node", "보조 노드 해제", "補助ノードの使用をやめる", "停止用作辅助节点", "Dejar de usar como nodo auxiliar"],
    ["Helper node removed", "보조 노드를 해제했습니다", "補助ノードを解除しました", "已移除辅助节点", "Nodo auxiliar quitado"],
    ["{host} is the helper node now", "이제 {host} 기기가 보조 노드입니다", "{host} が補助ノードになりました", "{host} 现在是辅助节点", "{host} es ahora el nodo auxiliar"],
    ["{host} will relay connections to this server for devices on other networks. It has to be reachable from the internet: a public address, or a router that opens ports for it. Continue?", "다른 네트워크의 기기가 {host} 기기를 거쳐 이 서버에 접속합니다. 그러려면 이 기기에 인터넷에서 접속할 수 있어야 합니다(공인 주소가 있거나, 공유기가 포트를 열어 주는 곳). 계속할까요?", "{host} が他のネットワークのデバイスからこのサーバーへの接続を中継します。このデバイスはインターネットから到達できる必要があります（グローバルアドレス、またはルーターがポートを開けられる環境）。続けますか？", "{host} 将为其他网络中的设备中继到此服务器的连接。它必须能从互联网访问（公网地址，或路由器能为它打开端口）。继续吗？", "{host} retransmitirá a este servidor las conexiones de dispositivos de otras redes. Debe ser accesible desde internet: una dirección pública o un router que le abra puertos. ¿Continuar?"],
    ["{host} will route {nets} for the other devices. Devices with full access to {host} can then reach the hosts there. Continue?", "다른 기기가 {host} 기기를 거쳐 {nets} 네트워크에 접속할 수 있게 합니다. {host}에 제한 없이 연결할 수 있는 모든 기기에 적용됩니다. 계속할까요?", "{host} が他のデバイスのために {nets} をルーティングします。{host} に制限なくアクセスできるデバイスは、そのネットワークの機器に接続できるようになります。続けますか？", "{host} 将为其他设备路由 {nets}。可不受限制访问 {host} 的设备将能访问该网络中的主机。继续吗？", "{host} enrutará {nets} para los demás dispositivos. Los que tengan acceso completo a {host} podrán llegar a los equipos de esa red. ¿Continuar?"],
    ["Routing stopped", "라우팅을 멈췄습니다", "ルーティングを停止しました", "已停止路由", "Enrutamiento detenido"],
    ["Security", "보안", "セキュリティ", "安全", "Seguridad"],
    ["Access rules", "접근 규칙", "アクセスルール", "访问规则", "Reglas de acceso"],
    ["Groups decide which devices connect to which. Access rules can narrow that, by device, tag or port.", "어떤 기기가 어디에 연결할 수 있는지는 그룹이 정합니다. 접근 규칙을 켜면 기기, 태그, 포트별로 더 제한할 수 있습니다.", "どのデバイスがどこに接続できるかは、グループが決めます。アクセスルールを使うと、デバイス、タグ、ポートごとにさらに制限できます。", "哪些设备可以连接到哪里由群组决定。访问规则可以按设备、标签或端口进一步限制。", "Los grupos deciden qué dispositivo se conecta a cuál. Las reglas de acceso pueden limitarlo más, por dispositivo, etiqueta o puerto."],
    ["Turn on access rules", "접근 규칙 켜기", "アクセスルールをオン", "开启访问规则", "Activar reglas de acceso"],
    ["Access rules turned on", "접근 규칙을 켰습니다", "アクセスルールをオンにしました", "已开启访问规则", "Reglas de acceso activadas"],
    ["Turn off access rules", "접근 규칙 끄기", "アクセスルールをオフ", "关闭访问规则", "Desactivar reglas de acceso"],
    ["Turn off access rules? They are deleted, and groups alone decide which devices connect to which.", "접근 규칙을 끕니다. 만들어 둔 규칙은 모두 지워지고, 연결은 그룹만으로 정해집니다.", "アクセスルールをオフにしますか？ルールはすべて削除され、接続はグループだけで決まります。", "要关闭访问规则吗？所有规则将被删除，连接仅由群组决定。", "¿Desactivar las reglas de acceso? Se eliminan, y solo los grupos deciden qué dispositivo se conecta a cuál."],
    ["Access rules turned off", "접근 규칙을 껐습니다", "アクセスルールをオフにしました", "已关闭访问规则", "Reglas de acceso desactivadas"],
    ["A connection needs a group and one of these rules to allow it. Replies always come back.", "그룹이 허용하고, 아래 규칙 중 하나에도 맞아야 연결됩니다. 응답은 항상 돌아옵니다.", "グループで許可され、さらに以下のルールのいずれかに合う接続だけができます。応答は常に戻ります。", "连接需要群组允许，并且符合下列规则之一。回复始终可以返回。", "Una conexión necesita que la permitan un grupo y una de estas reglas. Las respuestas siempre vuelven."],
    ["No rules: devices cannot reach each other.", "규칙이 없어 기기끼리 접속할 수 없습니다.", "ルールがないため、デバイス同士は接続できません。", "没有规则：设备之间无法互相访问。", "Sin reglas: los dispositivos no pueden conectarse entre sí."],
    ["all ports", "모든 포트", "すべてのポート", "所有端口", "todos los puertos"],
    ["Ports, e.g. tcp:22, 443, udp:5000-5100 (empty: all)", "포트 예: tcp:22, 443, udp:5000-5100 (비우면 전체)", "ポート 例: tcp:22, 443, udp:5000-5100（空欄ですべて）", "端口，例如 tcp:22, 443, udp:5000-5100（留空为全部）", "Puertos, p. ej. tcp:22, 443, udp:5000-5100 (vacío: todos)"],
    ["Remove rule", "규칙 삭제", "ルールを削除", "删除规则", "Quitar regla"],
    ["Rule added", "규칙을 추가했습니다", "ルールを追加しました", "已添加规则", "Regla añadida"],
    ["Rule removed", "규칙을 삭제했습니다", "ルールを削除しました", "已删除规则", "Regla quitada"],
    ["Device keys", "기기 키", "デバイスキー", "设备密钥", "Claves de dispositivos"],
    ["Device keys expire after", "기기 키 만료 기간", "デバイスキーの有効期間", "设备密钥有效期", "Las claves caducan a los"],
    ["Remove devices not seen for", "접속 없는 기기 자동 제거", "接続のないデバイスを自動削除", "自动移除未在线的设备", "Quitar dispositivos sin conexión durante"],
    ["Never", "안 함", "しない", "从不", "Nunca"],
    ["90 days", "90일", "90 日", "90 天", "90 días"],
    ["180 days", "180일", "180 日", "180 天", "180 días"],
    ["1 year", "1년", "1 年", "1 年", "1 año"],
    ["{n} days", "{n}일", "{n} 日", "{n} 天", "{n} días"],
    ["A device whose key expired is cut off until you renew it here or it joins again with an invite. The server's device and the helper node never expire.", "키가 만료된 기기는 여기서 갱신하거나 초대로 다시 참여할 때까지 연결이 끊깁니다. 서버 기기와 보조 노드는 만료되지 않습니다.", "キーの期限が切れたデバイスは、ここで更新するか招待で参加し直すまで切断されます。サーバーのデバイスと補助ノードは期限切れになりません。", "密钥过期的设备会断开连接，直到您在此续期或它用邀请重新加入。服务器所在设备和辅助节点永不过期。", "Un dispositivo con la clave caducada queda desconectado hasta que la renueves aquí o vuelva a unirse con una invitación. El dispositivo del servidor y el nodo auxiliar nunca caducan."],
    ["Settings saved", "설정을 저장했습니다", "設定を保存しました", "设置已保存", "Ajustes guardados"],
    ["VPN address range", "VPN 주소 범위", "VPN アドレス範囲", "VPN 地址范围", "Rango de direcciones VPN"],
    ["Change range…", "범위 변경…", "範囲を変更…", "更改范围…", "Cambiar rango…"],
    ["Change VPN address range", "VPN 주소 범위 변경", "VPN アドレス範囲を変更", "更改 VPN 地址范围", "Cambiar el rango de direcciones VPN"],
    ["Changing the range can change the VPN addresses of devices already on this network. Update devices running older versions of retail before changing it.", "범위를 변경하면 이미 연결된 기기의 VPN 주소가 바뀔 수 있습니다. 변경하기 전에 예전 버전의 retail을 쓰는 기기를 업데이트하세요.", "範囲を変更すると、参加済みのデバイスの VPN アドレスが変わることがあります。変更前に古いバージョンの retail を使用しているデバイスを更新してください。", "更改范围可能会改变已加入设备的 VPN 地址。更改前请更新使用旧版本 retail 的设备。", "Al cambiar el rango pueden cambiar las direcciones VPN de los dispositivos que ya forman parte de la red. Actualiza los que usen versiones antiguas de retail antes de cambiarlo."],
    ["Private IPv4 range (CIDR)", "사설 IPv4 범위 (CIDR)", "プライベート IPv4 範囲 (CIDR)", "专用 IPv4 范围（CIDR）", "Rango IPv4 privado (CIDR)"],
    ["Use a private IPv4 network with a prefix length from /8 to /29.", "접두사 길이가 /8에서 /29 사이인 사설 IPv4 네트워크를 입력하세요.", "プレフィックス長が /8 から /29 のプライベート IPv4 ネットワークを入力してください。", "请使用前缀长度为 /8 到 /29 的专用 IPv4 网络。", "Usa una red IPv4 privada con una longitud de prefijo de /8 a /29."],
    ["Save range", "범위 저장", "範囲を保存", "保存范围", "Guardar rango"],
    ["Backup", "백업", "バックアップ", "备份", "Copia de seguridad"],
    ["A backup holds this server's devices, groups, invites, rules and keys. Restore it on another device to move the server there; the devices keep their addresses and names.", "백업에는 이 서버의 기기, 그룹, 초대, 규칙, 키가 들어 있습니다. 다른 기기에서 복원하면 서버를 그리로 옮길 수 있고, 기기들은 주소와 이름을 그대로 유지합니다.", "バックアップにはこのサーバーのデバイス、グループ、招待、ルール、キーが含まれます。別のデバイスで復元するとサーバーを移せ、各デバイスはアドレスと名前をそのまま保ちます。", "备份包含此服务器的设备、群组、邀请、规则和密钥。在另一台设备上恢复即可把服务器迁移过去，各设备保留原有地址和名称。", "Una copia contiene los dispositivos, grupos, invitaciones, reglas y claves de este servidor. Restáurala en otro dispositivo para mover el servidor allí; los dispositivos conservan sus direcciones y nombres."],
    ["Passphrase", "암호 문구", "パスフレーズ", "密码短语", "Frase de contraseña"],
    ["Repeat passphrase", "암호 문구 확인", "パスフレーズ（確認）", "再次输入密码短语", "Repite la frase"],
    ["At least 8 characters", "8자 이상 입력하세요", "8 文字以上にしてください", "至少 8 个字符", "Al menos 8 caracteres"],
    ["The passphrases differ", "암호 문구가 서로 다릅니다", "パスフレーズが一致しません", "两次输入的密码短语不同", "Las frases no coinciden"],
    ["Choose a passphrase. You need it to restore the backup. Keep the file and the passphrase to yourself.", "암호 문구를 정하세요. 복원할 때 필요합니다. 백업 파일과 암호 문구는 다른 사람에게 보여 주지 마세요.", "パスフレーズを決めてください。復元時に必要です。バックアップファイルとパスフレーズは他の人に見せないでください。", "请设置密码短语，恢复时需要它。请不要让他人看到备份文件和密码短语。", "Elige una frase de contraseña. Hace falta para restaurar la copia. No compartas ni el archivo ni la frase."],
    ["Restore from a backup", "백업에서 복원", "バックアップから復元", "从备份恢复", "Restaurar una copia"],
    ["Replaces this device's server data with the backup's. The data it has now is kept aside. Turn the old server off first: devices can't connect properly while both are on.", "이 기기의 서버 데이터를 백업 내용으로 바꿉니다. 지금 데이터는 따로 남겨 둡니다. 예전 서버는 먼저 꺼 두세요. 둘 다 켜져 있으면 기기들이 제대로 연결되지 않습니다.", "このデバイスのサーバーデータをバックアップの内容に置き換えます。現在のデータは別に残します。古いサーバーは先に止めてください。両方が動いているとデバイスが正しく接続できません。", "用备份替换本设备的服务器数据，现有数据会另行保留。请先关闭旧服务器：两台同时运行时，设备无法正常连接。", "Sustituye los datos del servidor de este dispositivo por los de la copia. Los actuales se guardan aparte. Apaga antes el servidor antiguo: con los dos encendidos, los dispositivos no se conectan bien."],
    ["Backup file", "백업 파일", "バックアップファイル", "备份文件", "Archivo de copia"],
    ["Restore", "복원", "復元", "恢复", "Restaurar"],
    ["Restored. Turn the server on to continue.", "복원했습니다. 서버를 켜면 이어집니다.", "復元しました。サーバーをオンにすると再開します。", "已恢复。开启服务器即可继续。", "Restaurado. Enciende el servidor para continuar."],
    ["The device with the server does not answer. Is it on, and are both connected?", "서버가 있는 기기가 응답하지 않습니다. 그 기기가 켜져 있고 두 기기 모두 연결되어 있는지 확인하세요.", "サーバーのあるデバイスが応答しません。電源が入っていて、両方とも接続されているか確認してください。", "运行服务器的设备没有响应。请确认它已开机，且两台设备都已连接。", "El dispositivo con el servidor no responde. ¿Está encendido y están ambos conectados?"],
    ["This device may no longer manage that network.", "이 기기는 이제 그 네트워크를 관리할 수 없습니다.", "このデバイスは、もうそのネットワークを管理できません。", "本设备已不能管理该网络。", "Este dispositivo ya no puede gestionar esa red."],
    ["This is none of the programs.", "필요한 프로그램 파일이 아닙니다.", "必要なプログラムファイルではありません。", "这不是所需的程序文件。", "No es ninguno de los programas."],
    ["Access rules changed", "접근 규칙 변경", "アクセスルールを変更", "访问规则已更改", "Reglas de acceso cambiadas"],
    ["Device joined", "기기 참여", "デバイスが参加", "设备加入", "Dispositivo unido"],
    ["Expiry of device keys changed", "기기 키 만료 설정 변경", "デバイスキーの有効期間を変更", "设备密钥有效期已更改", "Caducidad de claves cambiada"],
    ["Group deleted", "그룹 삭제", "グループを削除", "群组已删除", "Grupo eliminado"],
    ["Groups changed", "그룹 변경", "グループを変更", "群组已更改", "Grupos cambiados"],
    ["Helper node changed", "보조 노드 변경", "補助ノードを変更", "辅助节点已更改", "Nodo auxiliar cambiado"],
    ["Invite created", "초대 생성", "招待を作成", "已创建邀请", "Invitación creada"],
    ["Invite expired by hand", "초대 만료 처리", "招待を期限切れに", "已使邀请过期", "Invitación caducada a mano"],
    ["Refused to join", "참여 거부", "参加を拒否", "拒绝加入", "Unión rechazada"],
    ["Address range changed", "주소 범위 변경", "アドレス範囲を変更", "地址范围已更改", "Rango de direcciones cambiado"],
    ["Server opened", "서버 열림", "サーバーを開始", "服务器已开启", "Servidor abierto"],
    ["Server closed", "서버 닫힘", "サーバーを停止", "服务器已关闭", "Servidor cerrado"],
    ["Removed a device", "기기 제거", "デバイスを削除", "移除设备", "Dispositivo quitado"],
    ["Renewed a key", "키 갱신", "キーを更新", "密钥已续期", "Clave renovada"],
    ["Approved routes", "라우팅 승인", "ルートを承認", "已批准路由", "Rutas aprobadas"],
    ["Tags changed", "태그 변경", "タグを変更", "标签已更改", "Etiquetas cambiadas"],
    ["Invite", "초대", "招待", "邀请", "Invitación"],
    ["just now", "방금", "たった今", "刚刚", "ahora mismo"],
    ["{names} and {n} more", "{names} 및 +{n}", "{names} ほか{n}件", "{names} 等另外 {n} 个", "{names} y {n} más"],
    ["Waiting for approval", "승인 대기 중", "承認待ち", "等待批准", "Por aprobar"],
    ["Role", "역할", "役割", "角色", "Función"],
    ["Tags", "태그", "タグ", "标签", "Etiquetas"],
    ["Routes", "라우팅", "ルーティング", "路由", "Rutas"],
    ["Key", "키", "キー", "密钥", "Clave"],
    ["Name on the network", "네트워크 이름", "ネットワークでの名前", "网络中的名称", "Nombre en la red"],
    ["Routes to approve", "승인할 라우팅이 있음", "承認待ちのルーティングあり", "有待批准的路由", "Rutas por aprobar"],
    ["Can't manage yet", "아직 관리할 수 없음", "まだ管理できません", "尚无法管理", "Aún no puede administrar"],
    ["Tags of '{host}'", "'{host}'의 태그", "「{host}」のタグ", "“{host}”的标签", "Etiquetas de «{host}»"],
    ["Separate them with commas. Access rules can name devices by their tags.", "쉼표로 구분하세요. 접근 규칙에서 태그로 기기를 가리킬 수 있습니다.", "カンマで区切ってください。アクセスルールでタグを使ってデバイスを指定できます。", "用逗号分隔。访问规则可以用标签指定设备。", "Sepáralas con comas. Las reglas de acceso pueden referirse a los dispositivos por etiqueta."],
    ["e.g. server, family", "예: server, family", "例: server, family", "例如 server, family", "p. ej. server, family"],
    ["{host} can manage this network in its retail app now", "이제 {host}의 retail 앱에서 이 네트워크를 관리할 수 있습니다", "{host} の retail アプリでこのネットワークを管理できるようになりました", "现在可以在 {host} 的 retail 应用中管理此网络", "{host} ya puede gestionar esta red en su app retail"],
    ["Remove and expire its invite", "제거하고 초대도 만료", "削除して招待も期限切れに", "移除并使其邀请过期", "Quitar y caducar su invitación"],
    ["Click again to remove both", "한 번 더 눌러 둘 다 처리", "もう一度押して両方実行", "再次点击以同时处理", "Pulsa de nuevo para ambos"],
    ["Runs the server", "서버 실행 중", "サーバーを実行中", "运行服务器", "Ejecuta el servidor"],
    ["Network to manage", "관리할 네트워크", "管理するネットワーク", "要管理的网络", "Red que gestionar"],
    ["Network of {host}", "{host}의 네트워크", "{host} のネットワーク", "{host} 的网络", "Red de {host}"],
    ["This device's network", "이 기기의 네트워크", "このデバイスのネットワーク", "本设备的网络", "Red de este dispositivo"],
    ["Add rule", "규칙 추가", "ルールを追加", "添加规则", "Añadir regla"],
    ["From", "출발", "送信元", "来源", "Desde"],
    ["To", "도착", "宛先", "目标", "Hasta"],
    ["Ports", "포트", "ポート", "端口", "Puertos"],
    ["Continue", "계속", "続ける", "继续", "Continuar"],
    ["Make a backup", "백업 만들기", "バックアップを作成", "创建备份", "Crear copia"],
    ["Make a backup…", "백업 만들기…", "バックアップを作成…", "创建备份…", "Crear copia…"],
    ["Backup saved as {file} in your downloads folder", "다운로드 폴더에 백업을 저장했습니다: {file}", "バックアップをダウンロードフォルダーに {file} として保存しました", "备份已保存到下载文件夹：{file}", "Copia guardada como {file} en tu carpeta de descargas"],
    ["To restore one, close the server under Connection first. The button is then on this page.", "복원하려면 먼저 연결 탭에서 서버를 닫으세요. 그러면 이 화면에 복원 버튼이 나옵니다.", "復元するには、先に「接続」でサーバーを閉じてください。この画面に復元ボタンが表示されます。", "要恢复备份，请先在“连接”中关闭服务器，之后此页面会出现恢复按钮。", "Para restaurar una, cierra antes el servidor en Conexión. El botón aparecerá en esta página."],
    ["Change log", "변경 기록", "変更履歴", "更改记录", "Registro de cambios"],
    ["Who joined, and what was changed on the server.", "누가 참여했고 서버에서 무엇이 바뀌었는지 보여 줍니다.", "参加したデバイスとサーバーでの変更を表示します。", "显示谁加入了，以及服务器上更改了什么。", "Quién se unió y qué se cambió en el servidor."],
    ["Show", "보기", "表示", "显示", "Mostrar"],
    ["Nothing has been changed yet.", "아직 바뀐 것이 없습니다.", "まだ変更はありません。", "还没有任何更改。", "Aún no ha cambiado nada."],
    ["Choose…", "고르기…", "選択…", "选择…", "Elegir…"],
    ["Programs for installers", "설치 파일에 들어가는 프로그램", "インストーラーに入るプログラム", "安装程序所含的程序", "Programas para los instaladores"],
    ["Ready", "준비됨", "準備完了", "就绪", "Listo"],
    ["Fetched from GitHub when needed", "필요할 때 GitHub에서 받음", "必要なときに GitHub から取得", "需要时从 GitHub 获取", "Se descargan de GitHub cuando hacen falta"],
    ["Missing: {files}", "없음: {files}", "不足: {files}", "缺少：{files}", "Faltan: {files}"],
    ["Fetch now", "지금 받기", "今すぐ取得", "立即获取", "Descargar ahora"],
    ["Add files…", "파일 추가…", "ファイルを追加…", "添加文件…", "Añadir archivos…"],
    ["Fetching…", "받는 중…", "取得中…", "获取中…", "Descargando…"],
    ["Changing it can cut this device off for a moment.", "바꾸면 이 기기의 연결이 잠시 끊길 수 있습니다.", "変更すると、このデバイスの接続が一時的に切れることがあります。", "更改后本设备的连接可能会暂时中断。", "Al cambiarlo, este dispositivo puede desconectarse un momento."],
];

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn every_row_is_filled_and_keeps_its_placeholders() {
        let mut seen = std::collections::HashSet::new();
        for row in TABLE {
            assert!(seen.insert(row[0]), "duplicate row {:?}", row[0]);
            let holes: Vec<&str> = row[0]
                .split('{')
                .skip(1)
                .filter_map(|s| s.split('}').next())
                .collect();
            for cell in &row[1..] {
                assert!(!cell.is_empty(), "empty translation of {:?}", row[0]);
                for h in &holes {
                    assert!(cell.contains(&format!("{{{h}}}")), "{cell:?} lost {{{h}}}");
                }
            }
        }
    }

    /// Held by tests that set the language, which is one for the whole process
    pub static LANGUAGE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn languages_switch_and_fall_back() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        set(LangPref::Ko);
        assert_eq!(tr("Quit"), "종료");
        assert_eq!(trf("{n} min ago", &[("n", &5)]), "5분 전");
        assert_eq!(tr("not in the table"), "not in the table");
        set(LangPref::En);
        assert_eq!(tr("Quit"), "Quit");
        assert_eq!(LangPref::parse("ko_KR.UTF-8"), Some(LangPref::Ko));
        assert_eq!(LangPref::parse("zh-Hans-CN"), Some(LangPref::Zh));
        assert_eq!(LangPref::parse("fr_FR"), None);
    }
}
