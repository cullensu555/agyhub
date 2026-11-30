//! HTTP/2 服务器：浏览器侧的唯一入口。
//!
//! 为什么必须是 HTTP/2（不可妥协）：
//!   Antigravity 前端一打开就同时建 6 个**永不结束**的流式订阅。
//!   HTTP/1.1 下浏览器对同一域名只给 6 个并发连接，被订阅占满后，
//!   后续请求（发消息、取认证状态、加载 main.js）全部排队超时。
//!   现象：页面能看，一操作就卡死。
//!
//!   注意这不是「性能优化」，是「能不能用」的问题。
//!
//! 与 Python 版的关键差别：
//!   Python 的 hyper-h2 里 `send_data` 超出流控窗口的部分**静默丢弃**
//!   （不报错），所以必须手写分片 + 等窗口，那段代码是踩过两次坑的产物。
//!   Rust 的 h2 crate 不会丢数据，但 `send_data` 是同步函数，
//!   不做 reserve 就发会**无界缓冲**（文档原话：this buffering is unbounded），
//!   转发大文件时内存会爆。所以统一走下面的 `send_flow()`：
//!   reserve_capacity → poll_capacity 等窗口 → 只发可用量。
//!   这才是正确的背压，也顺便替代了 Python 版手写的分片逻辑。
//!
//! 上游侧走 HTTP/1.1：每个请求自己建连、自己管，不受浏览器连接数限制。

use crate::{inject, proxy, upstream};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// 全局配置。
pub struct Ctx {
    pub token: TokenSource,
    pub verbose: bool,
    /// 根证书 PEM，供 `/__agy/ca.crt` 下载安装。
    pub ca_pem: String,
    /// 当前监听端口，引导页上会显示。
    pub port: u16,
}

/// 访问口令的来源。
///
/// ## 为什么不在启动时读一次就完事
///
/// 原来口令在启动时读进内存，之后不再变。菜单里「更换访问口令」只改了
/// 配置文件，正在跑的网关还认旧口令：**新链接打不开（401），旧链接照样能用**，
/// 和弹窗里说的"旧链接会失效"正好相反，换口令等于没换。
///
/// 现在每次校验都取当前值：配置文件里的口令最多缓存 1 秒。
/// 换口令立即生效，不需要重启服务（SSH 网页版也不用重建隧道）。
pub struct TokenSource {
    /// 环境变量 AGEHUB_TOKEN 指定的固定口令（命令行用户用）
    fixed: Option<String>,
    cache: std::sync::Mutex<(String, std::time::Instant)>,
}

impl TokenSource {
    pub fn new(fixed: Option<String>, initial: String) -> Self {
        Self {
            fixed,
            cache: std::sync::Mutex::new((initial, std::time::Instant::now())),
        }
    }

    pub fn get(&self) -> String {
        if let Some(t) = &self.fixed {
            return t.clone();
        }
        let mut g = match self.cache.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if g.1.elapsed() >= Duration::from_secs(1) {
            let t = crate::config::Config::load().token;
            if !t.is_empty() {
                g.0 = t;
            }
            g.1 = std::time::Instant::now();
        }
        g.0.clone()
    }
}

/// 在阻塞线程池里找上游（lsof/探测都是同步 IO，不能卡住异步工作线程）。
async fn find_upstream_async(force: bool) -> Option<u16> {
    tokio::task::spawn_blocking(move || upstream::find_upstream(force))
        .await
        .ok()
        .flatten()
}

/// 连上游；失败时清掉缓存重新找一次再连。
///
/// Antigravity 重启后端口会变，而上游端口有 30 秒缓存 ——
/// 不重试的话这 30 秒内所有请求都直接断开，页面一片空白。
async fn connect_upstream() -> Option<(proxy::Conn, u16)> {
    let port = find_upstream_async(false).await?;
    if let Ok(c) = proxy::Conn::connect(port).await {
        return Some((c, port));
    }
    upstream::invalidate();
    let port2 = find_upstream_async(true).await?;
    proxy::Conn::connect(port2).await.ok().map(|c| (c, port2))
}

/// 取一个局域网 IP 用于展示（引导页底部显示"本机地址"）。
///
/// 只用于显示，不参与任何逻辑判断 —— 所以取不到就返回占位符。
fn local_ip() -> String {
    crate::cert::local_ips()
        .into_iter()
        .find(|ip| !ip.is_loopback())
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "本机".into())
}

// ============================================================
// 流控发送
// ============================================================

/// 按流控窗口发一段数据，带**背压**。
///
/// 为什么必须这么做（这是本项目最容易出错的点）：
///
///   h2 crate 的 `send_data` 是**同步**函数，不返回 future。文档明确写着：
///   「不 reserve 直接 send_data 时，数据会被缓冲，容量被隐式申请……
///     但这种缓冲是无界的（unbounded）」。
///
///   也就是说：直接 `send_data` 不会丢数据（这点比 Python 的 hyper-h2 好），
///   但会**把整个响应堆进内存**。转发一个几百 MB 的文件时内存直接爆掉。
///
///   正确姿势是三步：
///     1. reserve_capacity(n)      —— 告诉连接「我打算发 n 字节」
///     2. poll_capacity() 等到位   —— 等对端回 WINDOW_UPDATE
///     3. capacity() 取实际可用量，只发这么多
///
///   这样窗口不足时会挂起（await），产生真正的背压：上游读得慢一点，
///   就不会把浏览器跟不上的数据全堆在内存里。
async fn send_flow(
    send: &mut h2::SendStream<Bytes>,
    mut data: Bytes,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    while !data.is_empty() {
        // 请求容量。每次只请求「还需要发多少」，连接会按窗口逐步满足。
        send.reserve_capacity(data.len());

        // 等到真有容量可用。
        // 用 poll_fn 把 poll_capacity 包装成 future —— h2 没提供 async 版本。
        let cap = match std::future::poll_fn(|cx| send.poll_capacity(cx)).await {
            Some(Ok(n)) => n,
            Some(Err(e)) => return Err(e.into()),
            // ⚠️ None = 流已被对端 RST / 整条连接已断，**不能再返回 Ok**。
            //
            // 这里原来返回 Ok(())，调用方（send_flow(...).await? 和
            // ws_tunnel 里的 .is_err()）都以为"发完了，一切正常"，
            // 于是继续死等上游下一包数据。浏览器早就刷新走人了，
            // 上游又静默不推 —— 这条任务和它握着的上游 socket 就永久挂住。
            // 这就是 fd 耗尽（accept 报 EMFILE）的根因之一：
            // 用户每次刷新页面都在漏一条上游连接。
            //
            // 改成报错，让调用方立刻跳出循环、drop 掉上游连接。
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "h2 stream closed by peer",
                )
                .into())
            }
        };

        let take = cap.min(data.len());
        // split_to 是零拷贝的：只移动 Bytes 的起始指针，不复制底层缓冲区。
        let head = data.split_to(take);
        send.send_data(head, false)?;
    }
    Ok(())
}

/// 发完并结束流。
async fn end_stream(
    send: &mut h2::SendStream<Bytes>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // 空的数据帧不占流控窗口，可以直接发。
    send.send_data(Bytes::new(), true)?;
    Ok(())
}

/// 绑定监听端口（与 serve 分开：调用方要在绑定成功后才登记"已就绪"）。
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("0.0.0.0", port)).await
}

/// 读当前进程的 fd 上限（软限制 / 硬限制）。
fn fd_limits() -> (u64, u64) {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0;
    if ok {
        (rl.rlim_cur as u64, rl.rlim_max as u64)
    } else {
        (0, 0)
    }
}

/// 数一下当前进程打开了多少个 fd（供 main 的水位日志复用）。
///
/// 用 `fcntl(fd, F_GETFD)` 逐个探：
///   - 返回 -1 且 errno 是 EBADF ⇒ 这个号没被占用；
///   - 其他情况（含 EINTR）⇒ 认为被占用。
/// 不依赖 `lsof`（部分公司电脑上被管控软件拦截，见 AGENTS.md 第 7 条）。
pub fn open_fd_count() -> usize {
    let (soft, _) = fd_limits();
    // 软限制为 0 或异常大时给个合理上限，避免扫上百万次。
    let upper = if soft == 0 {
        65536
    } else {
        soft.min(65536) as usize
    };
    let mut n = 0;
    for fd in 0..upper as libc::c_int {
        let r = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if r != -1 {
            n += 1;
        }
    }
    n
}

/// fd 耗尽时的诊断快照（节流：30 秒最多一条）。
///
/// EMFILE 之后 accept 会每 100ms 失败一次，不节流的话一分钟就是 600 条，
/// 日志立刻被淹没，反而看不到真正的信息。
pub fn log_fd_diagnosis_throttled() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 30 && last != 0 {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    log_fd_diagnosis();
}

/// fd 耗尽时的诊断快照，直接写进日志，方便事后定位。
///
/// 输出三样东西：
///   1. 软 / 硬限制 —— 撞顶时到底顶在哪个数上；
///   2. 当前打开的 fd 数 —— 和上限对照；
///   3. 到上游端口的连接数 —— 判断是不是上游连接堆积（本项目的典型病灶）。
///
/// 第 3 项用 `getpeername` 判断对端是不是回环，不依赖 `lsof`
/// （部分公司电脑上被管控软件拦截，见 AGENTS.md 第 7 条）。
fn log_fd_diagnosis() {
    let (soft, hard) = fd_limits();
    let open = open_fd_count();
    let (to_upstream, total_tcp) = count_loopback_conns();

    tracing::error!(
        "文件句柄耗尽！accept 失败 | 上限: 软={} 硬={} | 已用 fd: {}/{} | \
         回环连接(疑似上游堆积): {} 条 | 本进程 TCP 连接总数: {} 条",
        soft,
        hard,
        open,
        soft.max(1),
        to_upstream,
        total_tcp
    );

    if soft > 0 && open + 16 >= soft as usize {
        tracing::error!(
            "→ 已顶到上限，新连接全部会被拒。请把本行前后的日志整段发出来排查"
        );
    }
}

/// 统计本进程当前的 TCP 连接：返回 (到上游的连接数, 总数)。
///
/// 「到上游」= 对端是 127.0.0.1 的连接（上游 language_server 永远在回环）。
fn count_loopback_conns() -> (usize, usize) {
    let (soft, _) = fd_limits();
    let upper = if soft == 0 {
        65536
    } else {
        soft.min(65536) as usize
    };
    let mut to_up = 0;
    let mut total = 0;
    for fd in 0..upper as libc::c_int {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            continue;
        }
        let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        let r = unsafe {
            libc::getpeername(
                fd,
                &mut ss as *mut _ as *mut libc::sockaddr,
                &mut len,
            )
        };
        if r != 0 {
            continue; // 不是 socket（普通文件等）
        }
        total += 1;
        // 判断对端是不是回环（AF_INET 的 127.0.0.0/8）
        if ss.ss_family == libc::AF_INET as libc::sa_family_t {
            let sin = unsafe { &*(&ss as *const _ as *const libc::sockaddr_in) };
            let ip = u32::from_be(sin.sin_addr.s_addr);
            // 127.0.0.0/8 ⇒ 最高字节是 127
            if ip >> 24 == 127 {
                to_up += 1;
            }
        }
    }
    (to_up, total)
}

/// 启动 HTTPS/HTTP2 服务。
pub async fn serve(
    listener: TcpListener,
    tls: TlsAcceptor,
    ctx: Arc<Ctx>,
) -> std::io::Result<()> {
    tracing::info!("监听 0.0.0.0:{} (HTTPS/HTTP2)", ctx.port);

    loop {
        let (sock, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                // 文件句柄耗尽（EMFILE）时 accept 会立刻反复失败，
                // 不歇一下就是一个打满 CPU 的死循环。
                //
                // 顺手打一份 fd 快照：下次再撞这个错，日志里直接就有
                // 「上限多少 / 当前用了多少 / 多少条在等上游」，
                // 不用再 SSH 上去手工数。
                // 只在 EMFILE / ENFILE 时打，避免刷屏；节流到 30 秒一次，
                // 否则成百上千次失败会把日志写爆。
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EMFILE) | Some(libc::ENFILE)
                ) {
                    log_fd_diagnosis_throttled();
                } else {
                    tracing::warn!("accept 失败: {}", e);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        sock.set_nodelay(true).ok();
        let tls = tls.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_secs(15), tls.accept(sock)).await {
                Ok(Ok(stream)) => {
                    if let Err(e) = serve_conn(stream, ctx).await {
                        tracing::debug!("连接 {} 结束: {}", peer, e);
                    }
                }
                Ok(Err(e)) => tracing::debug!("TLS 握手失败 {}: {}", peer, e),
                Err(_) => tracing::debug!("TLS 握手超时 {}", peer),
            }
        });
    }
}

type TlsStream = tokio_rustls::server::TlsStream<TcpStream>;

async fn serve_conn(stream: TlsStream, ctx: Arc<Ctx>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // 底层 TCP 开 keepalive：手机锁屏、切 Wi-Fi/5G 时对端不发 FIN/RST，
    // 连接会变成半开状态。没有 keepalive 的话内核永远不认为它死了，
    // 它名下的流式订阅也就永远不会触发取消 —— 上游 socket 随着一起漏。
    //
    // 参数取「30 秒空闲开始探测、10 秒一次、连续 3 次无响应判死」：
    // 大约 1 分钟内清掉死连接，对正常使用（页面常开着）没有影响。
    {
        use std::os::fd::AsRawFd;
        let fd = stream.get_ref().0.as_raw_fd();
        let on: libc::c_int = 1;
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                &on as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let idle: libc::c_int = 30;
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPALIVE,
                &idle as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let intvl: libc::c_int = 10;
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPINTVL,
                &intvl as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let cnt: libc::c_int = 3;
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_KEEPCNT,
                &cnt as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }

    // enable_connect_protocol：声明支持 RFC 8441 extended CONNECT。
    // 浏览器在 HTTP/2 下就用这个（`:protocol: websocket`）发起 WebSocket。
    // 不声明的话浏览器会退回 HTTP/1.1 另开一条连接，白白占掉一个槽位 ——
    // 而连接槽位正是本项目最稀缺的资源。
    let mut conn = h2::server::Builder::new()
        .enable_connect_protocol()
        .initial_window_size(1024 * 1024)
        .initial_connection_window_size(8 * 1024 * 1024)
        .handshake(stream)
        .await?;

    // ---- HTTP/2 应用层心跳 ----
    //
    // h2 0.4 没有内建 keep_alive 选项，但提供了 `ping_pong()` 句柄：
    // 拿出来之后可以脱离 `accept()` 循环单独发 PING。
    //
    // 为什么必须有心跳：`conn.accept()` 只在收到新请求时返回。手机锁屏、
    // 换网、拔网线时对端不会发 FIN/RST，连接就静静挂在那里，服务端毫无察觉，
    // 它名下那 6 条流式订阅继续各占一条上游 socket —— 这就是 fd 耗尽的源头。
    //
    // PING 收不到 PONG ⇒ 连接已死 ⇒ 主动 shutdown，`accept()` 返回 None，
    // 循环退出，所有子流被取消，上游 socket 随之释放。
    //
    // 和 TCP keepalive 是两层保险：keepalive 管内核判死，
    // 这里管「TCP 还通但前端已经不响应」。
    let ping_task = match conn.ping_pong() {
        Some(mut pp) => Some(tokio::spawn(async move {
            let mut fails = 0u32;
            loop {
                tokio::time::sleep(Duration::from_secs(20)).await;
                // ping() 是 async，内部会等对端回 PONG；超时或连接断开即报错。
                let r = tokio::time::timeout(
                    Duration::from_secs(15),
                    pp.ping(h2::Ping::opaque()),
                )
                .await;
                match r {
                    Ok(Ok(_pong)) => fails = 0,
                    // ping 本身报错 = 连接已断，直接退出（accept 循环也会跟着结束）
                    Ok(Err(_)) => break,
                    // 超时：累计，连续 3 次判定死连接
                    Err(_) => {
                        fails += 1;
                        if fails >= 3 {
                            tracing::info!("HTTP/2 心跳连续 3 次超时，关闭这条连接");
                            break;
                        }
                    }
                }
            }
        })),
        None => None,
    };

    while let Some(result) = conn.accept().await {
        match result {
            Ok((req, respond)) => {
                let ctx = ctx.clone();
                // 每个 stream 单独一个任务：请求之间互不阻塞，
                // 长轮询/流式订阅不会卡住后面的静态资源请求。
                tokio::spawn(async move {
                    if let Err(e) = handle(req, respond, ctx).await {
                        tracing::debug!("请求处理失败: {}", e);
                    }
                });
            }
            Err(e) => {
                tracing::debug!("accept stream 失败: {}", e);
                break;
            }
        }
    }
    if let Some(t) = ping_task {
        t.abort();
    }
    Ok(())
}

async fn handle(
    req: Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    ctx: Arc<Ctx>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // ---- RFC 8441：HTTP/2 上的 WebSocket ----
    let is_ws = req.method() == Method::CONNECT
        && req
            .extensions()
            .get::<h2::ext::Protocol>()
            .map(|p| p.as_str().eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);

    if is_ws {
        return ws_tunnel(req, respond, ctx).await;
    }

    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let path = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let clean_path = path.split('?').next().unwrap_or("/").to_string();
    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();

    if ctx.verbose {
        tracing::info!("{} {}", method, path);
    }

    // ---- 旧版 manifest 的启动地址：跳回首页 ----
    //
    // 1.2.0 之前 manifest 的 start_url 是 "./"，相对 manifest 地址解析成 /__agy/，
    // 装到手机桌面的 App 一打开就是前端的 "Not found"。
    // 已经装好的那些不用重装：这里直接 302 到 /。
    if clean_path == "/__agy/" || clean_path == "/__agy" {
        let query = path.split_once('?').map(|(_, q)| format!("?{}", q)).unwrap_or_default();
        let resp = Response::builder()
            .status(StatusCode::FOUND)
            .header("location", format!("/{}", query))
            .header("cache-control", "no-store")
            .body(())?;
        let mut send = respond.send_response(resp, true)?;
        let _ = send.send_data(Bytes::new(), true);
        return Ok(());
    }

    // ---- 内置路由：免口令 ----
    //
    // 必须在鉴权之前拦。favicon 与 manifest 是浏览器自动发起的，
    // 不会带 ?t= 口令，走鉴权会被 401 挡掉 —— 标签页就永远显示默认图标、
    // PWA 也装不上。
    if let Some(asset) = inject::builtin_asset(&clean_path, &ctx.ca_pem) {
        let mut r = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", asset.content_type)
            .header("content-length", asset.body.len().to_string());
        if let Some(cc) = asset.cache {
            r = r.header("cache-control", cc);
        }
        let resp = r.body(()).unwrap();
        let mut send = respond.send_response(resp, asset.body.is_empty())?;
        if !asset.body.is_empty() {
            send_flow(&mut send, Bytes::from(asset.body)).await?;
            end_stream(&mut send).await?;
        }
        return Ok(());
    }

    // ---- 口令 ----
    let token = ctx.token.get();
    if !token_ok(&headers, &path, &token) {
        let body = AUTH_PAGE.as_bytes().to_vec();
        let resp = Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("content-type", "text/html; charset=utf-8")
            .header("content-length", body.len().to_string())
            .body(())?;
        let mut send = respond.send_response(resp, false)?;
        send_flow(&mut send, Bytes::from(body)).await?;
        end_stream(&mut send).await?;
        return Ok(());
    }

    // ---- 收完请求体 ----
    //
    // 必须边读边 release_capacity：h2 的接收窗口不会自动恢复，
    // 不释放的话对端发到 64KB 就停住，请求永远收不完
    // （现象：上传附件后发送按钮一直转圈）。
    let req_body = read_body(body, &ctx).await?;

    // ---- 找上游并连上 ----
    let (mut up, port) = match connect_upstream().await {
        Some(v) => v,
        None => {
            // 上游不可用 → 给引导页，而不是一句"not running"。
            //
            // 区分几种情况（没装 / 没开 / 没登录 / 开发机断线），
            // 因为用户该做的事完全不同。详见 inject::guide_html。
            let status = inject::detect_status();
            let html = inject::guide_html(status, &local_ip(), ctx.port);
            let body = html.into_bytes();

            let resp = Response::builder()
                // 用 200 而不是 5xx：浏览器对 5xx 有时会显示自己的
                // 错误页，盖掉我们精心写的引导内容。
                .status(StatusCode::OK)
                .header("content-type", "text/html; charset=utf-8")
                .header("content-length", body.len().to_string())
                .header("cache-control", "no-store")
                .body(())?;
            let mut send = respond.send_response(resp, false)?;
            send_flow(&mut send, Bytes::from(body)).await?;
            end_stream(&mut send).await?;
            return Ok(());
        }
    };

    up.send_request(method.as_str(), &path, &headers, &req_body, port)
        .await?;

    // 等响应头时也要能被浏览器取消。
    //
    // 场景：请求已经发给上游，浏览器在这十几毫秒里刷新了。
    // 上游还没回响应头（流式接口可能一直不回），如果只是 `up.read_head().await`
    // 就会一直等上游 —— 上游不吭声就一直挂着。
    // 这里用 select 同时等「浏览器 RST」和「上游响应头」，谁先到走谁。
    let head = tokio::select! {
        reset = std::future::poll_fn(|cx| respond.poll_reset(cx)) => {
            tracing::debug!("等上游响应头时浏览器已取消（{:?}），放弃该请求", reset);
            return Ok(());
        }
        h = up.read_head() => h?,
    };
    let mode = proxy::BodyMode::from_head(&head);

    // ---- HTML 需要整段读完才能注入 ----
    //
    // 不能流式：注入点必须在 </head> 之前，而 </head> 在文档末尾附近，
    // 流式转发时那段字节早就发出去了，没法再改。
    if head.is_html() {
        let raw = up.read_all(mode).await?;
        let text = String::from_utf8_lossy(&raw);
        let patched = inject::patch_html(&text, port);
        let out = patched.into_bytes();

        let mut r = Response::builder().status(StatusCode::from_u16(head.status).unwrap_or(StatusCode::OK));
        for (k, v) in forward_headers(&head, true) {
            r = r.header(k, v);
        }
        // ---- 种 cookie ----
        //
        // 这一步**绝对不能省**。首次通过 ?t=口令 进来时，必须把口令写进
        // cookie；否则后续 main.js / css / api 请求（都不带 ?t=）全部 401，
        // 页面就是一个白屏。
        //
        // 用 Long Max-Age（400 天）：装成 PWA 后要长期免输口令。
        // HttpOnly：JS 读不到，减少 XSS 泄口令面。
        // SameSite=Lax：同站正常，跨站不带，避免被别站引用。
        if !token.is_empty() && path.contains(&token) {
            r = r.header(
                "set-cookie",
                format!(
                    "agygate={}; Path=/; Max-Age=34560000; HttpOnly; SameSite=Lax",
                    token
                ),
            );
        }
        r = r.header("content-length", out.len().to_string());
        let resp = r.body(())?;
        let mut send = respond.send_response(resp, out.is_empty())?;
        if !out.is_empty() {
            send_flow(&mut send, Bytes::from(out)).await?;
            end_stream(&mut send).await?;
        }
        return Ok(());
    }

    // ---- 其余：流式转发 ----
    let mut r = Response::builder().status(StatusCode::from_u16(head.status).unwrap_or(StatusCode::OK));
    for (k, v) in forward_headers(&head, false) {
        r = r.header(k, v);
    }
    let resp = r.body(())?;
    let mut send = respond.send_response(resp, false)?;

    let mut m = mode;
    loop {
        // ⚠️ 必须同时监听浏览器侧的 RST_STREAM。
        //
        // 原来这里只有 `up.next_chunk(m).await?`：浏览器刷新 / 关标签页后，
        // 只要上游暂时没数据可推，这个 await 就永远挂着，永远不会去发数据，
        // 也就永远发现不了浏览器已经走了 —— 任务和上游 socket 一起泄漏。
        //
        // 现在把「等上游数据」和「等浏览器取消」放在同一个 select 里：
        // 谁先就绪走谁，浏览器一刷新就立刻退出循环、drop 上游连接。
        let chunk = tokio::select! {
            // 浏览器取消（RST_STREAM 或整条连接断开）
            reset = std::future::poll_fn(|cx| send.poll_reset(cx)) => {
                tracing::debug!("流式转发：浏览器侧已取消（{:?}），关闭上游连接", reset);
                return Ok(());
            }
            r = up.next_chunk(m) => r?,
        };
        match chunk {
            Some(chunk) => {
                if let proxy::BodyMode::Length(rem) = m {
                    m = proxy::BodyMode::Length(rem.saturating_sub(chunk.len()));
                }
                // 带背压转发：窗口不够就挂起等 WINDOW_UPDATE，
                // 而不是把整段响应急着塞进内存缓冲。
                send_flow(&mut send, chunk).await?;
            }
            None => break,
        }
    }
    end_stream(&mut send).await?;
    Ok(())
}

/// 读完整请求体，边读边释放接收窗口。
async fn read_body(
    mut body: h2::RecvStream,
    _ctx: &Ctx,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let mut out = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk?;
        // 关键：不释放窗口，对端发到 64KB 就永久停住。
        body.flow_control().release_capacity(chunk.len())?;
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// 挑选要转发给浏览器的响应头。
fn forward_headers(head: &proxy::Head, for_html: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in &head.headers {
        let lk = k.to_ascii_lowercase();
        match lk.as_str() {
            // 逐跳头：h2 里没有意义，转发会造成协议错误
            "connection" | "keep-alive" | "transfer-encoding" | "upgrade"
            | "proxy-connection" => continue,
            // content-length 我们自己算：注入后长度变了。
            // 即便不注入，上游给的长度也可能与实际不符（chunked 场景）。
            "content-length" => continue,
            // 我们强制上游 identity 编码，这个头不该出现；
            // 万一出现，转发出去会让浏览器尝试解压未压缩的字节。
            "content-encoding" => continue,
            _ => {}
        }
        if for_html && lk == "cache-control" {
            // 注入后的 HTML 不要缓存：改了注入内容后用户刷新就该看到新版，
            // 否则会出现「改了没生效」的错觉。
            out.push((k.clone(), "no-store".to_string()));
            continue;
        }
        out.push((k.clone(), v.clone()));
    }
    out
}

/// 口令校验：cookie 或 query 里带 ?t=。
fn token_ok(headers: &[(String, String)], path: &str, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cookie") {
            for part in v.split(';') {
                let part = part.trim();
                if let Some(rest) = part.strip_prefix("agygate=") {
                    if rest == token {
                        return true;
                    }
                }
            }
        }
    }
    path.contains(token)
}

// ============================================================
// WebSocket 隧道
// ============================================================

/// 把 h2 的 extended CONNECT 转成普通 WebSocket 握手发给上游，
/// 之后在两条字节流之间做透明搬运。
///
/// 为什么不做 WebSocket 帧解析：
///   握手完成后两端都是**裸字节流**（帧已经含在数据里），
///   直接互转即可。不解析就不需要处理压缩扩展、ping/pong、
///   分片帧这些细节，天然透明。
async fn ws_tunnel(
    req: Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    ctx: Arc<Ctx>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let mut body = req.into_body();

    // WebSocket 同样要鉴权：原来这里没查口令，
    // 知道端口的人不带口令也能直接连上实时通道。
    if !token_ok(&headers, &path, &ctx.token.get()) {
        let resp = Response::builder().status(StatusCode::UNAUTHORIZED).body(())?;
        let mut s = respond.send_response(resp, true)?;
        let _ = s.send_data(Bytes::new(), true);
        return Ok(());
    }

    let bad_gateway = |mut respond: h2::server::SendResponse<Bytes>| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let resp = Response::builder().status(StatusCode::BAD_GATEWAY).body(())?;
        let mut s = respond.send_response(resp, true)?;
        let _ = s.send_data(Bytes::new(), true);
        Ok(())
    };

    let mut port = match find_upstream_async(false).await {
        Some(p) => p,
        None => return bad_gateway(respond),
    };

    if ctx.verbose {
        tracing::info!("[ws] {}", path);
    }

    let mut up = match TcpStream::connect((proxy::UPSTREAM_HOST, port)).await {
        Ok(s) => s,
        Err(_) => {
            upstream::invalidate();
            port = match find_upstream_async(true).await {
                Some(p) => p,
                None => return bad_gateway(respond),
            };
            match TcpStream::connect((proxy::UPSTREAM_HOST, port)).await {
                Ok(s) => s,
                Err(_) => return bad_gateway(respond),
            }
        }
    };
    up.set_nodelay(true).ok();

    // 组装上游 Upgrade 握手
    let key = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| {
            // 浏览器在 h2 下通常不带 key（RFC 8441 不需要），自己造一个
            use std::time::{SystemTime, UNIX_EPOCH};
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            b64_16(n)
        });

    let mut hs = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {}\r\n",
        path,
        proxy::UPSTREAM_HOST,
        port,
        key
    );
    for (k, v) in &headers {
        let lk = k.to_ascii_lowercase();
        if lk.starts_with(':')
            || matches!(
                lk.as_str(),
                "host"
                    | "connection"
                    | "upgrade"
                    | "sec-websocket-version"
                    | "sec-websocket-key"
                    | "content-length"
                    | "accept-encoding"
            )
        {
            continue;
        }
        hs.push_str(&format!("{}: {}\r\n", k, v));
    }
    hs.push_str("\r\n");
    up.write_all(hs.as_bytes()).await?;

    // 读上游握手响应
    let mut raw: Vec<u8> = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(15), up.read(&mut tmp)).await??;
        if n == 0 {
            let resp = Response::builder().status(StatusCode::BAD_GATEWAY).body(())?;
            let mut s = respond.send_response(resp, true)?;
            let _ = s.send_data(Bytes::new(), true);
            return Ok(());
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(p) = find(&raw, b"\r\n\r\n") {
            break p;
        }
        if raw.len() > 64 * 1024 {
            break 0;
        }
    };

    let head_txt = String::from_utf8_lossy(&raw[..hdr_end]).to_string();
    let ok = head_txt
        .lines()
        .next()
        .map(|l| l.contains(" 101 "))
        .unwrap_or(false);

    if !ok {
        tracing::warn!("[ws] 上游拒绝升级: {}", head_txt.lines().next().unwrap_or(""));
        let resp = Response::builder().status(StatusCode::BAD_GATEWAY).body(())?;
        let mut s = respond.send_response(resp, true)?;
        let _ = s.send_data(Bytes::new(), true);
        return Ok(());
    }

    // ⚠️ 握手响应读完，缓冲区里 \r\n\r\n 之后可能已经带着上游立刻推送的
    // 首批数据（Antigravity 的 /connect-websocket 就是回 101 的同一次
    // flush 里把初始状态一起推过来）。
    // 这段必须原样转发 —— 早期 Python 版直接丢弃，导致建连后第一批实时
    // 事件丢失：界面停在旧状态，必须手动刷新才看到最新。
    // 特征：丢失字节数随 TCP 分包时机变化，而「读到的字节数」与
    // 「发出去的字节数」完全相等（丢在读完之后）。
    let tail = raw[(hdr_end + 4).min(raw.len())..].to_vec();

    // RFC 8441：成功用 200 表示
    let resp = Response::builder().status(StatusCode::OK).body(())?;
    let mut send = respond.send_response(resp, false)?;

    // 拆成读写两半：两个方向要并发跑，不能互相阻塞。
    // （WebSocket 是双向持续流动的，串行处理会导致一边推数据时另一边读不到。）
    let (mut up_r, mut up_w) = up.into_split();

    // ---- 上游 → h2 ----
    let to_browser = tokio::spawn(async move {
        // 先把跟随握手一起读到的首批数据送出去。
        // 顺序不能颠倒：这批字节产生时间早于后续 read 的内容。
        if !tail.is_empty() && send_flow(&mut send, Bytes::from(tail)).await.is_err() {
            return;
        }
        let mut buf = vec![0u8; 16384];
        loop {
            match up_r.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    // 带背压转发：浏览器读得慢时这里的 await 会挂起，
                    // 上游数据就积压在内核缓冲区，不会堆进本进程内存。
                    if send_flow(&mut send, Bytes::copy_from_slice(&buf[..n]))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = send.send_data(Bytes::new(), true);
    });

    // ---- h2 → 上游 ----
    loop {
        match body.data().await {
            Some(Ok(chunk)) => {
                if body.flow_control().release_capacity(chunk.len()).is_err() {
                    break;
                }
                if up_w.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            Some(Err(_)) => break,
            None => break,
        }
    }
    // 浏览器侧关闭 → 通知上游。shutdown 写方向即可，
    // 上游收到 EOF 后会自己收尾再关读方向。
    let _ = up_w.shutdown().await;

    // 等上游读方向结束，保证 tail 与后续数据都发完再返回。
    // 不 await 的话函数返回会 drop respond，那条 stream 被 RST，
    // 浏览器侧看到的是「连接突然断开」。
    //
    // ⚠️ 但**不能无限等**：浏览器已经走了，上游（尤其经 SSH 隧道转发的远端）
    // 可能迟迟不回 EOF。原来这里是无条件 `to_browser.await`，
    // 结果就是浏览器关一次页面就漏一条到上游的 socket。
    // 给一个短宽限：够把最后几包发完就行，超时直接 abort 掉，
    // 两个半连接随任务结束一起释放。
    match tokio::time::timeout(Duration::from_secs(5), to_browser).await {
        Ok(_) => {}
        Err(_) => {
            tracing::debug!("WebSocket 收尾超时（浏览器已断开），强制释放上游连接");
        }
    }
    Ok(())
}

/// 造一个 base64 编码的 16 字节伪随机串（WebSocket-Key 用）。
///
/// RFC 6455 要求 16 字节随机数 base64 后作为 key，上游只做
/// 「回显 + 固定 GUID 做 SHA1」，不校验随机性，所以时间戳派生够用。
fn b64_16(seed: u64) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = [0u8; 16];
    let mut x = seed | 1;
    for b in bytes.iter_mut() {
        // xorshift，够用且不需依赖 rand
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xff) as u8;
    }
    let mut s = String::with_capacity(24);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            s.push(T[(n >> 6) as usize & 63] as char);
        } else {
            s.push('=');
        }
        if chunk.len() > 2 {
            s.push(T[n as usize & 63] as char);
        } else {
            s.push('=');
        }
    }
    s
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 未授权页面。
const AUTH_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>需要口令 · Antigravity Hub</title>
<style>
  html,body{height:100%;margin:0}
  body{display:flex;align-items:center;justify-content:center;
       font:16px/1.6 -apple-system,BlinkMacSystemFont,"PingFang SC",sans-serif;
       background:#f5f5f7;color:#1d1d1f}
  .box{max-width:420px;padding:32px 28px;background:#fff;border-radius:16px;
       box-shadow:0 4px 24px rgba(0,0,0,.08);text-align:center}
  h1{font-size:19px;margin:0 0 12px}
  p{font-size:14px;color:#6e6e73;margin:0 0 8px}
  code{background:#f5f5f7;padding:2px 6px;border-radius:5px;font-size:13px}
  .hint{margin-top:16px;font-size:13px;color:#86868b}
</style></head><body>
<div class="box">
  <h1>需要口令才能进入</h1>
  <p>请使用电脑上 AgyHub 给出的链接打开，链接里带有 <code>?t=</code> 口令。</p>
  <p>以前能打开、现在打不开？口令可能刚被更换过。</p>
  <p class="hint">在电脑屏幕右上角菜单栏点 AgyHub 图标 →「复制链接」或「显示二维码」，重新打开即可。</p>
</div></body></html>
"#;
