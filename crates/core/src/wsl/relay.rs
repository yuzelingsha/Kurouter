use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashMap, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc, watch},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const OPEN: u8 = 1;
const DATA: u8 = 2;
const END: u8 = 3;
const RESET: u8 = 4;
const READY: u8 = 5;
const FAILED: u8 = 6;
const CREDIT: u8 = 7;
const WINDOW: usize = 4;
const CHUNK: usize = 16 * 1024;
const CONNECTIONS: usize = 32;
const IDLE: Duration = Duration::from_secs(300);
const VERSION: &[u8] = b"kurouter-wsl-2";

struct Frame {
    kind: u8,
    id: u32,
    data: Vec<u8>,
}
struct Slot {
    credit: Arc<Semaphore>,
    tx: mpsc::Sender<Option<Vec<u8>>>,
    cancel: CancellationToken,
    ended: bool,
}

async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> Result<Frame> {
    let mut header = [0; 9];
    input
        .read_exact(&mut header)
        .await
        .context("WSL 连接已断开")?;
    let length = u32::from_le_bytes(header[5..9].try_into()?) as usize;
    ensure!(length <= CHUNK, "WSL 转发帧过大");
    let mut data = vec![0; length];
    input
        .read_exact(&mut data)
        .await
        .context("WSL 转发帧不完整")?;
    Ok(Frame {
        kind: header[0],
        id: u32::from_le_bytes(header[1..5].try_into()?),
        data,
    })
}

async fn write_frame(output: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> Result<()> {
    let mut header = [0; 9];
    header[0] = frame.kind;
    header[1..5].copy_from_slice(&frame.id.to_le_bytes());
    header[5..9].copy_from_slice(&(frame.data.len() as u32).to_le_bytes());
    output.write_all(&header).await?;
    output.write_all(&frame.data).await?;
    output.flush().await?;
    Ok(())
}

pub(super) async fn read_ready(input: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let frame = read_frame(input)
        .await
        .context("WSL 转发助手未就绪，请检查 Linux 助手版本和端口")?;
    if frame.kind == FAILED {
        bail!("{}", String::from_utf8_lossy(&frame.data));
    }
    ensure!(
        frame.kind == READY && frame.id == 0 && frame.data == VERSION,
        "WSL 转发助手版本不匹配"
    );
    Ok(())
}

pub(super) async fn guest(
    input: impl AsyncRead + Unpin + Send + 'static,
    mut output: impl AsyncWrite + Unpin + Send + 'static,
    port: u16,
) -> Result<()> {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
        Ok(listener) => listener,
        Err(_) => {
            write_frame(
                &mut output,
                &Frame {
                    kind: FAILED,
                    id: 0,
                    data: format!("WSL 本机端口 {port} 已被占用，未启动转发").into_bytes(),
                },
            )
            .await?;
            bail!("WSL 转发端口不可用");
        }
    };
    write_frame(
        &mut output,
        &Frame {
            kind: READY,
            id: 0,
            data: VERSION.to_vec(),
        },
    )
    .await?;
    run(input, output, Some(listener), 0, CancellationToken::new()).await
}

pub(super) async fn host(
    input: impl AsyncRead + Unpin + Send + 'static,
    output: impl AsyncWrite + Unpin + Send + 'static,
    destination: u16,
    cancel: CancellationToken,
) -> Result<()> {
    run(input, output, None, destination, cancel).await
}

// Credits limit each direction to WINDOW unacknowledged frames. A slow TCP
// consumer applies pressure only to its own connection, never to the dispatcher.
async fn connection(
    socket: TcpStream,
    id: u32,
    mut input: mpsc::Receiver<Option<Vec<u8>>>,
    output: mpsc::Sender<Frame>,
    control: mpsc::Sender<Frame>,
    credit: Arc<Semaphore>,
    cancel: CancellationToken,
) -> Result<()> {
    let (mut reader, mut writer) = socket.into_split();
    let (activity, mut progress) = watch::channel(());
    let idle = async {
        loop {
            match timeout(IDLE, progress.changed()).await {
                Ok(Ok(())) => {}
                _ => return Err::<(), _>(anyhow::anyhow!("WSL 连接空闲超时")),
            }
        }
    };
    let send = async {
        let mut buffer = vec![0; CHUNK];
        loop {
            let permit = credit.acquire().await.context("WSL 连接已关闭")?;
            let size = reader.read(&mut buffer).await?;
            let _ = activity.send(());
            if size > 0 {
                permit.forget();
            } else {
                drop(permit);
            }
            timeout(
                IDLE,
                output.send(Frame {
                    kind: if size == 0 { END } else { DATA },
                    id,
                    data: buffer[..size].to_vec(),
                }),
            )
            .await
            .context("WSL 转发等待超时")?
            .map_err(|_| anyhow::anyhow!("WSL 转发已关闭"))?;
            if size == 0 {
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    let receive = async {
        while let Some(packet) = input.recv().await {
            let _ = activity.send(());
            match packet {
                Some(data) => {
                    timeout(IDLE, writer.write_all(&data))
                        .await
                        .context("WSL 客户端写入超时")??;
                    control
                        .send(Frame {
                            kind: CREDIT,
                            id,
                            data: Vec::new(),
                        })
                        .await
                        .map_err(|_| anyhow::anyhow!("WSL 转发已关闭"))?;
                }
                None => {
                    writer.shutdown().await?;
                    return Ok::<_, anyhow::Error>(());
                }
            }
        }
        Ok(())
    };
    tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        result = async { tokio::try_join!(send, receive)?; Ok(()) } => result,
        result = idle => result,
    }
}

fn control(queue: &mpsc::Sender<Frame>, kind: u8, id: u32) -> Result<()> {
    queue
        .try_send(Frame {
            kind,
            id,
            data: Vec::new(),
        })
        .map_err(|_| anyhow::anyhow!("WSL 控制队列已满或关闭"))
}

async fn run(
    mut input: impl AsyncRead + Unpin + Send + 'static,
    mut output: impl AsyncWrite + Unpin + Send + 'static,
    listener: Option<TcpListener>,
    destination: u16,
    cancel: CancellationToken,
) -> Result<()> {
    let (frames, mut incoming) = mpsc::channel(8);
    let read_stop = cancel.clone();
    let reader = tokio::spawn(async move {
        loop {
            match read_frame(&mut input).await {
                Ok(frame) => {
                    if frames.send(frame).await.is_err() {
                        break;
                    }
                }
                Err(_) => {
                    read_stop.cancel();
                    break;
                }
            }
        }
    });
    let (tx, mut rx) = mpsc::channel::<Frame>(32);
    let (controls, mut control_rx) = mpsc::channel::<Frame>(CONNECTIONS * (WINDOW + 4));
    let mut writer = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                biased;
                Some(frame) = control_rx.recv() => frame,
                Some(frame) = rx.recv() => frame,
                else => break,
            };
            write_frame(&mut output, &frame).await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let mut slots: HashMap<u32, Slot> = HashMap::new();
    let mut tasks: JoinSet<(u32, Result<()>)> = JoinSet::new();
    let mut next_id = 1_u32;
    let pump = async {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                result = &mut writer => { result.context("WSL 转发任务异常")??; bail!("WSL 转发已关闭"); }
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    let (id, result) = result.context("WSL 连接任务异常")?;
                    slots.remove(&id);
                    if result.is_err() { control(&controls, RESET, id)?; }
                }
                accepted = async { listener.as_ref().unwrap().accept().await }, if listener.is_some() && tasks.len() < CONNECTIONS => {
                    let (socket, _) = accepted.context("WSL 本机连接失败")?;
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let stop = cancel.child_token();
                    let credit = Arc::new(Semaphore::new(WINDOW));
                    let (incoming, receiver) = mpsc::channel(WINDOW + 1);
                    slots.insert(id, Slot { tx: incoming, cancel: stop.clone(), ended: false, credit: credit.clone() });
                    control(&controls, OPEN, id)?;
                    let outgoing = tx.clone(); let notifications = controls.clone();
                    tasks.spawn(async move { (id, connection(socket, id, receiver, outgoing, notifications, credit, stop).await) });
                }
                frame = incoming.recv() => {
                    let frame = frame.context("WSL 转发读取已关闭")?;
                    match frame.kind {
                        OPEN => {
                            ensure!(listener.is_none() && frame.id != 0 && frame.data.is_empty() && !slots.contains_key(&frame.id), "WSL 连接指令不正确");
                            if tasks.len() >= CONNECTIONS { control(&controls, RESET, frame.id)?; continue; }
                            let id = frame.id;
                            let stop = cancel.child_token();
                            let credit = Arc::new(Semaphore::new(WINDOW));
                            let (incoming, receiver) = mpsc::channel(WINDOW + 1);
                            slots.insert(id, Slot { tx: incoming, cancel: stop.clone(), ended: false, credit: credit.clone() });
                            let outgoing = tx.clone(); let notifications = controls.clone();
                            tasks.spawn(async move {
                                let result = tokio::select! {
                                    _ = stop.cancelled() => Ok(()),
                                    result = async {
                                        let socket = timeout(Duration::from_secs(5), TcpStream::connect((Ipv4Addr::LOCALHOST, destination))).await.context("Windows 网关连接超时")??;
                                        connection(socket, id, receiver, outgoing, notifications, credit, stop.clone()).await
                                    } => result,
                                };
                                (id, result)
                            });
                        }
                        DATA | END => {
                            if let Some(slot) = slots.get_mut(&frame.id) {
                                ensure!(!slot.ended, "WSL 连接已结束");
                                if frame.kind == END { ensure!(frame.data.is_empty(), "WSL 结束帧不正确"); slot.ended = true; }
                                let packet = if frame.kind == END { None } else { Some(frame.data) };
                                if slot.tx.try_send(packet).is_err() { slot.cancel.cancel(); control(&controls, RESET, frame.id)?; }
                            }
                        }
                        CREDIT => {
                            ensure!(frame.data.is_empty(), "WSL 流控帧不正确");
                            if let Some(slot) = slots.get(&frame.id) {
                                ensure!(slot.credit.available_permits() < WINDOW, "WSL 流控窗口不正确");
                                slot.credit.add_permits(1);
                            }
                        }
                        RESET => { if let Some(slot) = slots.remove(&frame.id) { slot.cancel.cancel(); } }
                        _ => bail!("WSL 转发指令不正确"),
                    }
                }
            }
        }
    };
    let result = tokio::select! { _ = cancel.cancelled() => Ok(()), result = pump => result };
    cancel.cancel();
    reader.abort();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    writer.abort();
    result
}
