use super::*;
use pockettsql_engine::session::mars::Environment;

struct Request {
    sid: u16,
    kind: PacketType,
    status: u8,
    body: Vec<u8>,
}

struct BatchResult {
    prefix: Vec<u8>,
    out: TdsWorkOutcome,
}

fn execute_request(
    sess: &mut Session,
    mut req: Request,
    client_ce: bool,
    max_body: usize,
) -> BatchResult {
    let mut prefix = Vec::new();
    let header = match req.kind {
        PacketType::SqlBatch | PacketType::Rpc | PacketType::TransactionManager
            if req.status & 2 == 0 =>
        {
            let Some(header) = crate::packet::transaction_header(&req.body) else {
                // Never execute an ambiguous COMMIT as an exclusive request.
                encode_error(
                    &mut prefix,
                    &SqlError::internal("Invalid MARS transaction header."),
                );
                encode_done(&mut prefix, 0xfd, 2, 0, 0);
                return BatchResult {
                    prefix,
                    out: TdsWorkOutcome::Raw(Vec::new()),
                };
            };
            Some(header)
        }
        _ => None,
    };
    // Process RESET before determining which transaction belongs to this
    // batch. IGNORE must still discard the request without executing it.
    if matches!(req.kind, PacketType::SqlBatch | PacketType::Rpc)
        && req.status & 2 == 0
        && req.status & 0x18 != 0
    {
        if let Err(error) = reset_for_request(sess, req.status, &mut prefix) {
            encode_error(&mut prefix, &error);
            encode_done(
                &mut prefix,
                if req.kind == PacketType::Rpc {
                    0xfe
                } else {
                    0xfd
                },
                2,
                0,
                0,
            );
            return BatchResult {
                prefix,
                out: TdsWorkOutcome::Raw(Vec::new()),
            };
        }
        req.status &= !0x18;
    }
    let initial = sess.transaction_descriptor();
    let mut out = sess.with_mars_requests(header, |sess| {
        execute_tds_request_outcome(sess, req.kind, req.status, req.body, client_ce, max_body)
    });
    if let TdsWorkOutcome::Outputs { outputs, .. } = &mut out
        && let Err(error) = sess.finish_mars_batch(initial, outputs)
    {
        outputs.push(ExecOutput::Error(error));
    }
    BatchResult { prefix, out }
}

struct Worker {
    sid: u16,
    task: tokio::task::JoinHandle<(Box<Session>, bool, BatchResult)>,
    interrupt: Option<Box<dyn FnOnce() + Send>>,
    abandoned: bool,
    deadline: Option<tokio::time::Instant>,
}

impl Worker {
    fn cancel(&mut self) {
        self.deadline = None;
        if let Some(stop) = self.interrupt.take() {
            stop();
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn flush_sid_out(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    sid: u16,
    state: &mut MarsSidState,
) -> std::io::Result<bool> {
    let mut sent_any = false;
    while state.seq_out < state.peer_wndw {
        let Some(pkt) = state.pending_out.pop_front() else {
            break;
        };
        state.seq_out += 1;
        let hdr = SmpHeader {
            flags: SMP_DATA,
            sid,
            length: (SmpHeader::SIZE + pkt.len()) as u32,
            seqnum: state.seq_out,
            wndw: state.seq_in + 4,
        };
        write_smp_frame(stream, hdr, &pkt).await?;
        sent_any = true;
    }
    Ok(sent_any)
}

pub(super) async fn handle_mars_connection(
    stream: TdsStream,
    session: Box<Session>,
    max_packet_size: usize,
    client_ce: bool,
    max_message: usize,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    let (mut reader, mut stream) = tokio::io::split(stream);
    let spid = session.session_id as u16;
    let max_body = max_packet_size.saturating_sub(PacketHeader::SIZE).max(512);
    let mut queue = VecDeque::<Request>::new();
    let mut active: Option<Worker> = None;
    let mut published = Arc::new(Environment::capture(&session));
    let mut session: Option<Box<Session>> = Some(session);
    let mut sids: HashMap<u16, MarsSidState> = HashMap::new();

    loop {
        // read_exact may already have consumed a partial SMP header when the
        // engine completes. Retain this future until the entire frame arrives.
        let read = crate::smp::read_smp_frame_limited(
            &mut reader,
            max_message.saturating_add(PacketHeader::SIZE),
        );
        tokio::pin!(read);
        let frame = loop {
            if active.is_none()
                && let Some(req) = queue.pop_front()
            {
                let mut sess = session.take().expect("idle MARS session");
                let environment = Arc::clone(&published);
                let (ih, flag) = sess.interrupt_handle();
                active = Some(Worker {
                    sid: req.sid,
                    abandoned: false,
                    deadline: timeout.map(|d| tokio::time::Instant::now() + d),
                    interrupt: Some(Box::new(move || {
                        flag.store(true, std::sync::atomic::Ordering::Release);
                        ih.interrupt();
                    })),
                    task: tokio::task::spawn_blocking(move || {
                        let _collation = sess.enter_database_collation();
                        let restored = environment.apply(&mut sess);
                        let publish = restored.is_ok();
                        let out = match restored {
                            Ok(()) => execute_request(&mut sess, req, client_ce, max_body),
                            Err(error) => BatchResult {
                                prefix: Vec::new(),
                                out: TdsWorkOutcome::Outputs {
                                    outputs: vec![ExecOutput::Error(error)],
                                    is_rpc: req.kind == PacketType::Rpc,
                                },
                            },
                        };
                        (sess, publish, out)
                    }),
                });
            }
            let Some(job) = active.as_mut() else {
                break read.await?;
            };
            let deadline = job.deadline;
            let res = tokio::select! {
                frame = &mut read => break frame?,
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                } => {
                    job.cancel();
                    continue;
                }
                res = &mut job.task => res,
            };
            let (
                mut sess,
                publish,
                BatchResult {
                    prefix: mut bytes,
                    out,
                },
            ) = res.map_err(std::io::Error::other)?;
            let cancelled = job.interrupt.take().is_none();
            let sid = job.sid;
            if !job.abandoned
                && let Some(st) = sids.get_mut(&sid)
            {
                if cancelled {
                    bytes.extend(encode_attention(&mut sess, out));
                } else {
                    match out {
                        TdsWorkOutcome::Raw(raw) if bytes.is_empty() => bytes = raw,
                        TdsWorkOutcome::Raw(raw) => bytes.extend(raw),
                        TdsWorkOutcome::Outputs { outputs, is_rpc } => encode_traced(
                            &mut bytes,
                            &outputs,
                            is_rpc,
                            client_ce,
                            max_body,
                            sess.take_transaction_trace().into(),
                        ),
                        TdsWorkOutcome::Bulk(result) => {
                            encode_bulk(&mut bytes, result, sess.take_transaction_trace().into())
                        }
                    }
                }
                st.pending_out.extend(frame_tds_packets(
                    PacketType::TabularResult,
                    spid,
                    max_packet_size,
                    &bytes,
                ));
                flush_sid_out(&mut stream, sid, st).await?;
                // Preserve logical batch completion order across flow control.
                // The engine may finish materializing a reader long before
                // the last response packet can leave this SID.
                if publish {
                    if st.pending_out.is_empty() {
                        Arc::make_mut(&mut published).update(&sess);
                    } else {
                        st.completion = Some(Environment::capture(&sess));
                    }
                }
            }
            session = Some(sess);
            active = None;
        };
        let Some((hdr, payload)) = frame else { break };
        let sid = hdr.sid;
        if (hdr.flags & SMP_SYN) != 0 {
            debug!(sid, wndw = hdr.wndw, "MARS SMP SYN");
            if sids.contains_key(&sid) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "duplicate SMP session",
                ));
            }
            sids.insert(
                sid,
                MarsSidState {
                    completion: None,
                    seq_in: 0,
                    seq_out: 0,
                    peer_wndw: hdr.wndw.max(1),
                    in_buf: Vec::new(),
                    tds_type: None,
                    tds_status: 0,
                    tds_payload: Vec::new(),
                    pending_out: VecDeque::new(),
                },
            );
            let ack = SmpHeader {
                flags: SMP_ACK,
                sid,
                length: SmpHeader::SIZE as u32,
                seqnum: 0,
                wndw: 4,
            };
            write_smp_frame(&mut stream, ack, &[]).await?;
            continue;
        }

        if (hdr.flags & SMP_FIN) != 0 {
            debug!(sid, "MARS SMP FIN");
            queue.retain(|r| r.sid != sid);
            if let Some(job) = active.as_mut().filter(|j| j.sid == sid) {
                job.abandoned = true;
                job.cancel();
            }
            let (seq_out, wndw) = sids
                .remove(&sid)
                .map(|st| (st.seq_out, st.seq_in + 4))
                .unwrap_or((0, 4));
            let fin = SmpHeader {
                flags: SMP_FIN,
                sid,
                length: SmpHeader::SIZE as u32,
                seqnum: seq_out,
                wndw,
            };
            write_smp_frame(&mut stream, fin, &[]).await?;
            continue;
        }

        if (hdr.flags & SMP_ACK) != 0 {
            if let Some(st) = sids.get_mut(&sid) {
                st.peer_wndw = st.peer_wndw.max(hdr.wndw);
                flush_sid_out(&mut stream, sid, st).await?;
                if st.pending_out.is_empty()
                    && let Some(completed) = st.completion.take()
                {
                    published = Arc::new(completed);
                }
            }
            continue;
        }

        if (hdr.flags & SMP_DATA) != 0 {
            let mut completed_requests: Vec<(PacketType, u8, Vec<u8>)> = Vec::new();
            let Some(st) = sids.get_mut(&sid) else {
                warn!(sid, "MARS SMP DATA for unknown SID");
                continue;
            };
            st.seq_in = hdr.seqnum;
            st.peer_wndw = st.peer_wndw.max(hdr.wndw);
            if st.in_buf.len().saturating_add(payload.len()) > max_message {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("MARS SMP buffer exceeded max_message_bytes ({max_message})"),
                ));
            }
            st.in_buf.extend_from_slice(&payload);

            while st.in_buf.len() >= PacketHeader::SIZE {
                let pkt_len = u16::from_be_bytes([st.in_buf[2], st.in_buf[3]]) as usize;
                if pkt_len < PacketHeader::SIZE {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid TDS packet length inside SMP DATA: {pkt_len}"),
                    ));
                }
                if st.in_buf.len() < pkt_len {
                    break;
                }
                let raw_pkt: Vec<u8> = st.in_buf.drain(..pkt_len).collect();
                let mut hdr_arr = [0u8; 8];
                hdr_arr.copy_from_slice(&raw_pkt[..8]);
                let tds_hdr = PacketHeader::from_bytes(&hdr_arr)?;
                if st.tds_type.is_none() {
                    st.tds_type = Some(tds_hdr.packet_type);
                    st.tds_status = tds_hdr.status;
                }
                if st.tds_payload.len().saturating_add(raw_pkt.len() - 8) > max_message {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("MARS TDS payload exceeded max_message_bytes ({max_message})"),
                    ));
                }
                st.tds_payload.extend_from_slice(&raw_pkt[8..]);

                if (tds_hdr.status & 0x01) != 0 {
                    let pkt_type = st.tds_type.take().unwrap_or(tds_hdr.packet_type);
                    let pkt_status = tds_hdr.completed_status(st.tds_status);
                    st.tds_status = 0;
                    let tds_payload = std::mem::take(&mut st.tds_payload);
                    completed_requests.push((pkt_type, pkt_status, tds_payload));
                }
            }
            if st.in_buf.is_empty() && st.in_buf.capacity() > 16 * 1024 {
                st.in_buf = Vec::new();
            }

            for (kind, status, body) in completed_requests {
                if kind == PacketType::Attention {
                    if let Some(job) = active.as_mut().filter(|j| j.sid == sid && !j.abandoned) {
                        job.cancel();
                    } else {
                        // A request cancelled before dispatch never enters
                        // the engine. Distinguish it from a reader discarding
                        // an already produced response or a late attention.
                        let pending = queue
                            .iter()
                            .position(|r| r.sid == sid)
                            .and_then(|index| queue.remove(index));
                        st.pending_out.clear();
                        let mut done = Vec::new();
                        if pending.is_some_and(|r| {
                            matches!(r.kind, PacketType::SqlBatch | PacketType::Rpc)
                        }) {
                            encode_error(
                                &mut done,
                                &SqlError::new(
                                    3980,
                                    16,
                                    1,
                                    "The request failed to run because the batch is aborted, this can be caused by abort signal sent from client, or another request is running in the same session, which makes the session busy.",
                                ),
                            );
                        }
                        encode_done(&mut done, 0xfd, 0x20, 0, 0);
                        st.pending_out.extend(frame_tds_packets(
                            PacketType::TabularResult,
                            spid,
                            max_packet_size,
                            &done,
                        ));
                    }
                } else {
                    if queue.iter().any(|r| r.sid == sid)
                        || queue
                            .iter()
                            .fold(body.len(), |n, r| n.saturating_add(r.body.len()))
                            > max_message
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "MARS request queue limit exceeded",
                        ));
                    }
                    queue.push_back(Request {
                        sid,
                        kind,
                        status,
                        body,
                    });
                }
            }
            let sent = flush_sid_out(&mut stream, sid, st).await?;
            if st.pending_out.is_empty()
                && let Some(completed) = st.completion.take()
            {
                published = Arc::new(completed);
            }
            if !sent {
                let ack = SmpHeader {
                    flags: SMP_ACK,
                    sid,
                    length: SmpHeader::SIZE as u32,
                    seqnum: st.seq_out,
                    wndw: st.seq_in + 4,
                };
                write_smp_frame(&mut stream, ack, &[]).await?;
            }
        }
    }

    Ok(())
}
