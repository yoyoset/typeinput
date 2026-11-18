//! tip.dll <-> server.exe 的进程间协议(命名管道上的带长度前缀的帧)。
//!
//! 设计要点(为什么这样):
//!  - 手写二进制而不是 serde:tip.dll 被注入到每个应用进程里,体积和依赖越少越好。
//!  - 每个连接以 Hello 开头,双方交换协议版本。DLL 更新必须等所有应用释放旧 DLL(见 v2 §4.5),
//!    所以新旧版本会长期共存;遇到不认识的消息类型返回 Unknown,而不是崩溃或断开。
//!  - 全部是纯函数(编码/解码/成帧),不碰管道,可以脱离 Windows 测试。
//!
//! 编码:小端;字符串 = u32 字节数 + UTF-8;bool = u8;Option 用前置 u8 标记。

use std::io::{self, Read, Write};

pub const VERSION: u8 = 1;
/// 单帧上限。候选列表最多几十条,1MB 足够,同时防止坏数据让对端分配巨量内存。
pub const MAX_FRAME: usize = 1 << 20;

pub const MOD_SHIFT: u8 = 1;
pub const MOD_CAPS: u8 = 2;
pub const MOD_CTRL: u8 = 4;
pub const MOD_ALT: u8 = 8;
/// 按键释放(Shift 单击切中英文这类规则靠它)。
pub const MOD_RELEASE: u8 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Hello { version: u8, pid: u32, exe: String },
    /// `ch` 是 tip 按当前键盘布局和修饰键算出的 Unicode 字符(没有则 0);`vk` 是 Windows 虚拟键码。
    /// 没有"试探"变体:librime 没有 dry-run,tip 在 OnTestKeyDown 里真处理一次并缓存结果,
    /// OnKeyDown 复用缓存(和小狼毫的做法一致)。
    Key { session: u32, vk: u32, ch: u32, mods: u8 },
    /// 焦点离开/回来。失去焦点时服务端清掉组词(应用已经把 composition 终结了)。
    Focus { session: u32, gained: bool },
    Clear { session: u32 },
    /// 点选当前页第 index 个候选(0 起)。
    Select { session: u32, index: u32 },
    /// tip 报告光标矩形(屏幕坐标)和"服务端是否该自己画候选窗"。
    Pos { session: u32, visible: bool, x: i32, y: i32, h: i32 },
    Bye { session: u32 },
    /// 取当前应显示的内容(含异步算出来的纠错候选)。服务端没有主动推送通道时,前端用它拉取:
    /// 测试用它验证异步结果;游戏这类 UILess 应用靠它(定时拉取)才能显示稍后才算出的纠错候选。
    Poll { session: u32 },
    /// 取输入状态(中/英、简/繁),给语言栏图标用。
    GetStatus { session: u32 },
    /// 切换一个状态位:`TOGGLE_ASCII` 或 `TOGGLE_TRADITIONAL`。应答是切换后的 `Response::Status`。
    Toggle { session: u32, what: u8 },
    /// 同步用户词库(Rime 的 `sync_user_data`):把本账户的学习结果写进 `<user_dir>/sync/`,
    /// 并合并那里已有的其它安装(跨账户同步靠把 sync 目录指向同一处)。
    /// 应答立刻返回 `Ok`,真正的同步在后台线程做(一次可能几秒,不能卡打字)。
    Sync { session: u32 },
    /// 设置界面保存配置后,让 server 热加载当前可在线修改的选项。
    ReloadSettings { session: u32 },
}

pub const TOGGLE_ASCII: u8 = 1;
pub const TOGGLE_TRADITIONAL: u8 = 2;

/// 输入状态。新增的消息类型,老版本 tip 不会发也不认识——协议向后兼容(老 tip 收到 Unknown 只会降级)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Status {
    /// true = 英文(直通)模式。
    pub ascii: bool,
    /// true = 繁体输出(通繁/港繁/臺繁任一)。
    pub traditional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cand {
    pub text: String,
    pub comment: String,
}

/// 服务端告诉前端"现在该显示什么"。None 表示没有组词中的内容。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ui {
    pub preedit: String,
    /// 光标在 preedit 里的字节偏移(UTF-8)。
    pub caret: u32,
    pub cands: Vec<Cand>,
    pub highlighted: u32,
    pub page: u32,
    pub last_page: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    HelloAck { version: u8, session: u32 },
    Key { eat: bool, commit: Option<String>, ui: Option<Ui> },
    Ok,
    Err(String),
    /// 收到不认识的请求类型(对端版本更新)。
    Unknown(u8),
    Status(Status),
    /// 这个会话在 server 端不存在了(比如 server 重启过、会话被清理)。tip 收到后应断开重连。
    /// 新增消息类型:老 tip 不认识会当成 `Unknown`,无害。
    NoSession,
    /// server 已连接,但 Rime 引擎/会话还没就绪。按键没有被消费,tip 可以安全重试同一个键。
    NotReady,
}

// ---------- 编码 ----------
struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v)
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes())
    }
    fn bool(&mut self, v: bool) {
        self.u8(v as u8)
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
}

struct R<'a>(&'a [u8]);

#[derive(Debug, PartialEq, Eq)]
pub struct DecodeError(pub &'static str);
type D<T> = Result<T, DecodeError>;

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> D<&'a [u8]> {
        if self.0.len() < n {
            return Err(DecodeError("数据被截断"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> D<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> D<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> D<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn bool(&mut self) -> D<bool> {
        Ok(self.u8()? != 0)
    }
    fn str(&mut self) -> D<String> {
        let n = self.u32()? as usize;
        if n > MAX_FRAME {
            return Err(DecodeError("字符串长度不合理"));
        }
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| DecodeError("字符串不是合法 UTF-8"))
    }
}

pub fn encode_request(r: &Request) -> Vec<u8> {
    let mut w = W(Vec::new());
    match r {
        Request::Hello { version, pid, exe } => {
            w.u8(1);
            w.u8(*version);
            w.u32(*pid);
            w.str(exe);
        }
        Request::Key { session, vk, ch, mods } => {
            w.u8(2);
            w.u32(*session);
            w.u32(*vk);
            w.u32(*ch);
            w.u8(*mods);
        }
        Request::Focus { session, gained } => {
            w.u8(3);
            w.u32(*session);
            w.bool(*gained);
        }
        Request::Clear { session } => {
            w.u8(4);
            w.u32(*session);
        }
        Request::Select { session, index } => {
            w.u8(5);
            w.u32(*session);
            w.u32(*index);
        }
        Request::Pos { session, visible, x, y, h } => {
            w.u8(6);
            w.u32(*session);
            w.bool(*visible);
            w.i32(*x);
            w.i32(*y);
            w.i32(*h);
        }
        Request::Bye { session } => {
            w.u8(7);
            w.u32(*session);
        }
        Request::Poll { session } => {
            w.u8(8);
            w.u32(*session);
        }
        Request::GetStatus { session } => {
            w.u8(9);
            w.u32(*session);
        }
        Request::Toggle { session, what } => {
            w.u8(10);
            w.u32(*session);
            w.u8(*what);
        }
        Request::Sync { session } => {
            w.u8(11);
            w.u32(*session);
        }
        Request::ReloadSettings { session } => {
            w.u8(12);
            w.u32(*session);
        }
    }
    w.0
}

/// 解码请求。失败分两种:`Err(Ok(type))` 是类型号不认识(对端版本更新,应回 Response::Unknown),
/// `Err(Err(e))` 是数据本身损坏。
pub fn decode_request(buf: &[u8]) -> Result<Request, Result<u8, DecodeError>> {
    let mut r = R(buf);
    let t = r.u8().map_err(Err)?;
    let res: D<Option<Request>> = (|| {
        Ok(Some(match t {
            1 => Request::Hello { version: r.u8()?, pid: r.u32()?, exe: r.str()? },
            2 => Request::Key { session: r.u32()?, vk: r.u32()?, ch: r.u32()?, mods: r.u8()? },
            3 => Request::Focus { session: r.u32()?, gained: r.bool()? },
            4 => Request::Clear { session: r.u32()? },
            5 => Request::Select { session: r.u32()?, index: r.u32()? },
            6 => Request::Pos { session: r.u32()?, visible: r.bool()?, x: r.i32()?, y: r.i32()?, h: r.i32()? },
            7 => Request::Bye { session: r.u32()? },
            8 => Request::Poll { session: r.u32()? },
            9 => Request::GetStatus { session: r.u32()? },
            10 => Request::Toggle { session: r.u32()?, what: r.u8()? },
            11 => Request::Sync { session: r.u32()? },
            12 => Request::ReloadSettings { session: r.u32()? },
            _ => return Ok(None),
        }))
    })();
    match res {
        Ok(Some(q)) => Ok(q),
        Ok(None) => Err(Ok(t)),
        Err(e) => Err(Err(e)),
    }
}

fn enc_ui(w: &mut W, u: &Ui) {
    w.str(&u.preedit);
    w.u32(u.caret);
    w.u32(u.cands.len() as u32);
    for c in &u.cands {
        w.str(&c.text);
        w.str(&c.comment);
    }
    w.u32(u.highlighted);
    w.u32(u.page);
    w.bool(u.last_page);
}

fn dec_ui(r: &mut R) -> D<Ui> {
    let preedit = r.str()?;
    let caret = r.u32()?;
    let n = r.u32()? as usize;
    if n > 4096 {
        return Err(DecodeError("候选数量不合理"));
    }
    let mut cands = Vec::with_capacity(n);
    for _ in 0..n {
        cands.push(Cand { text: r.str()?, comment: r.str()? });
    }
    Ok(Ui { preedit, caret, cands, highlighted: r.u32()?, page: r.u32()?, last_page: r.bool()? })
}

pub fn encode_response(r: &Response) -> Vec<u8> {
    let mut w = W(Vec::new());
    match r {
        Response::HelloAck { version, session } => {
            w.u8(1);
            w.u8(*version);
            w.u32(*session);
        }
        Response::Key { eat, commit, ui } => {
            w.u8(2);
            w.bool(*eat);
            match commit {
                Some(s) => {
                    w.u8(1);
                    w.str(s)
                }
                None => w.u8(0),
            }
            match ui {
                Some(u) => {
                    w.u8(1);
                    enc_ui(&mut w, u)
                }
                None => w.u8(0),
            }
        }
        Response::Ok => w.u8(3),
        Response::Err(s) => {
            w.u8(4);
            w.str(s);
        }
        Response::Unknown(t) => {
            w.u8(5);
            w.u8(*t);
        }
        Response::Status(s) => {
            w.u8(6);
            w.bool(s.ascii);
            w.bool(s.traditional);
        }
        Response::NoSession => w.u8(7),
        Response::NotReady => w.u8(8),
    }
    w.0
}

pub fn decode_response(buf: &[u8]) -> D<Response> {
    let mut r = R(buf);
    Ok(match r.u8()? {
        1 => Response::HelloAck { version: r.u8()?, session: r.u32()? },
        2 => {
            let eat = r.bool()?;
            let commit = if r.u8()? == 1 { Some(r.str()?) } else { None };
            let ui = if r.u8()? == 1 { Some(dec_ui(&mut r)?) } else { None };
            Response::Key { eat, commit, ui }
        }
        3 => Response::Ok,
        4 => Response::Err(r.str()?),
        5 => Response::Unknown(r.u8()?),
        6 => Response::Status(Status { ascii: r.bool()?, traditional: r.bool()? }),
        7 => Response::NoSession,
        8 => Response::NotReady,
        // 对端比我们新、回了我们不认识的类型:当作 Unknown 而不是协议错误
        t => Response::Unknown(t),
    })
}

// ---------- 成帧 ----------
pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "帧过大"));
    }
    // 长度和负载合成一次写入:管道上少一次系统调用,也避免对端读到半帧
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)
}

pub fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "帧长度超过上限"));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt_req(r: Request) {
        assert_eq!(decode_request(&encode_request(&r)), Ok(r));
    }

    #[test]
    fn requests_roundtrip() {
        rt_req(Request::Hello { version: VERSION, pid: 4242, exe: "D2R.exe".into() });
        rt_req(Request::Key { session: 7, vk: 0x41, ch: 'a' as u32, mods: MOD_SHIFT | MOD_CAPS | MOD_RELEASE });
        rt_req(Request::Focus { session: 1, gained: false });
        rt_req(Request::Clear { session: 1 });
        rt_req(Request::Select { session: 1, index: 3 });
        rt_req(Request::Pos { session: 1, visible: true, x: -100, y: 2000, h: 18 });
        rt_req(Request::Bye { session: 9 });
        rt_req(Request::Poll { session: 4 });
        rt_req(Request::GetStatus { session: 5 });
        rt_req(Request::Toggle { session: 6, what: TOGGLE_TRADITIONAL });
        rt_req(Request::Sync { session: 7 });
        rt_req(Request::ReloadSettings { session: 8 });
    }

    #[test]
    fn responses_roundtrip() {
        let ui = Ui {
            preedit: "ni hao".into(),
            caret: 6,
            cands: vec![
                Cand { text: "你好".into(), comment: "".into() },
                Cand { text: "泥壕".into(), comment: "ni".into() },
            ],
            highlighted: 1,
            page: 0,
            last_page: true,
        };
        for r in [
            Response::HelloAck { version: VERSION, session: 3 },
            Response::Key { eat: true, commit: Some("你好".into()), ui: Some(ui) },
            Response::Key { eat: false, commit: None, ui: None },
            Response::Ok,
            Response::Err("引擎未就绪".into()),
            Response::Unknown(99),
            Response::Status(Status { ascii: true, traditional: false }),
            Response::Status(Status { ascii: false, traditional: true }),
            Response::NoSession,
            Response::NotReady,
        ] {
            assert_eq!(decode_response(&encode_response(&r)), Ok(r));
        }
    }

    #[test]
    fn unknown_request_type_is_reported_not_fatal() {
        assert_eq!(decode_request(&[200, 1, 2, 3]), Err(Ok(200)));
    }

    #[test]
    fn unknown_response_type_becomes_unknown() {
        assert_eq!(decode_response(&[77]), Ok(Response::Unknown(77)));
    }

    #[test]
    fn truncated_and_garbage_do_not_panic() {
        let full = encode_request(&Request::Hello { version: 1, pid: 1, exe: "abc.exe".into() });
        for n in 0..full.len() {
            assert!(matches!(decode_request(&full[..n]), Err(Err(_)))); // 任何截断都是 Err,不能 panic
        }
        // 字符串长度声明远大于实际
        let mut bad = vec![1u8, 1, 0, 0, 0, 0];
        bad.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(decode_request(&bad), Err(Err(_))));
        // 非法 UTF-8
        let bad = vec![1u8, 1, 0, 0, 0, 0, 2, 0, 0, 0, 0xff, 0xfe];
        assert!(matches!(decode_request(&bad), Err(Err(_))));
        assert!(decode_request(&[]).is_err());
    }

    #[test]
    fn frames_roundtrip_and_limit() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"hello").unwrap();
        write_frame(&mut buf, b"").unwrap();
        let mut c = io::Cursor::new(buf);
        assert_eq!(read_frame(&mut c).unwrap(), b"hello");
        assert_eq!(read_frame(&mut c).unwrap(), b"");
        assert!(read_frame(&mut c).is_err()); // EOF
        let mut huge = (MAX_FRAME as u32 + 1).to_le_bytes().to_vec();
        huge.extend_from_slice(&[0; 8]);
        assert_eq!(read_frame(&mut io::Cursor::new(huge)).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
