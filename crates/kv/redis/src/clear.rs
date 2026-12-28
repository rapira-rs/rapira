//! Scope-bounded `clear()` and bounded cluster `UNLINK` helpers for Redis.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use redis::aio::ConnectionLike;
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{MultipleNodeRoutingInfo, RoutingInfo, SingleNodeRoutingInfo, Slot};
use redis::{Cmd, ErrorKind, RedisError, RedisResult, Value};
use tokio::sync::Semaphore;

use crate::MAX_CLUSTER_BATCH_CONCURRENCY;
use crate::cluster::PrimaryEndpoint;

const SCAN_COUNT: usize = 500;
const CLUSTER_SLOTS: usize = 16_384;

/// Escapes Redis `SCAN MATCH` glob metacharacters (`\`, `*`, `?`, `[`, `]`) in `prefix` and appends `*`.
fn escape_glob_prefix(prefix: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1);
    for &b in prefix {
        if matches!(b, b'\\' | b'*' | b'?' | b'[' | b']') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'*');
    out
}

fn build_scan_cmd(cursor: &[u8], pattern: &[u8]) -> Cmd {
    let mut cmd = redis::cmd("SCAN");
    cmd.arg(cursor)
        .arg("MATCH")
        .arg(pattern)
        .arg("COUNT")
        .arg(SCAN_COUNT);
    cmd
}

pub(crate) async fn clear_standalone_with_prefix<C: ConnectionLike>(
    conn: &mut C,
    prefix: &[u8],
) -> RedisResult<()> {
    let pattern = escape_glob_prefix(prefix);
    let mut cursor = b"0".to_vec();
    loop {
        let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) =
            build_scan_cmd(&cursor, &pattern).query_async(conn).await?;
        if !keys.is_empty() {
            let mut del = redis::cmd("UNLINK");
            for key in &keys {
                del.arg(key);
            }
            let _: i64 = del.query_async(conn).await?;
        }
        if next_cursor == b"0" {
            break;
        }
        cursor = next_cursor;
    }
    Ok(())
}

/// Groups prefixed keys directly into one single-slot `UNLINK` command per hash slot.
pub(crate) fn build_slot_unlink_cmds<'a>(
    keys: impl IntoIterator<Item = &'a [u8]>,
    prefix: &[u8],
) -> Vec<Cmd> {
    let mut by_slot: HashMap<Slot, Cmd> = HashMap::new();
    for key in keys {
        crate::with_prefixed_key(prefix, key, |pk| {
            by_slot
                .entry(Slot::for_key(pk))
                .or_insert_with(|| redis::cmd("UNLINK"))
                .arg(pk);
        });
    }
    by_slot.into_values().collect()
}

/// Executes per-slot `UNLINK` commands with bounded concurrency so every unreachable primary errors.
pub(crate) async fn run_cluster_unlink_cmds(
    cluster: &ClusterConnection,
    cmds: Vec<Cmd>,
) -> RedisResult<()> {
    run_cluster_unlink_cmds_with_permits(cluster, cmds, None).await
}

async fn run_cluster_unlink_cmds_with_permits(
    cluster: &ClusterConnection,
    cmds: Vec<Cmd>,
    permits: Option<&Semaphore>,
) -> RedisResult<()> {
    if cmds.is_empty() {
        return Ok(());
    }
    stream::iter(cmds.into_iter().map(|cmd| {
        let mut conn = cluster.clone();
        async move {
            let _permit = match permits {
                Some(sem) => Some(
                    sem.acquire()
                        .await
                        .expect("cluster clear semaphore is never closed"),
                ),
                None => None,
            };
            let _: i64 = cmd.query_async(&mut conn).await?;
            Ok::<(), RedisError>(())
        }
    }))
    .buffer_unordered(MAX_CLUSTER_BATCH_CONCURRENCY)
    .try_for_each(|()| async { Ok(()) })
    .await
}

async fn unlink_cluster_keys(
    cluster: &ClusterConnection,
    keys: Vec<Vec<u8>>,
    permits: &Semaphore,
) -> RedisResult<()> {
    let cmds = build_slot_unlink_cmds(keys.iter().map(Vec::as_slice), b"");
    run_cluster_unlink_cmds_with_permits(cluster, cmds, Some(permits)).await
}

struct NodeEndpoint<'a> {
    host: &'a str,
    port: u16,
}

fn unexpected_reply(msg: &'static str) -> RedisError {
    (ErrorKind::UnexpectedReturnType, msg).into()
}

fn split_node_addr(addr: &str) -> RedisResult<NodeEndpoint<'_>> {
    let (host, port_str) = addr
        .rsplit_once(':')
        .ok_or_else(|| unexpected_reply("malformed cluster node address"))?;
    if host.is_empty() {
        return Err(unexpected_reply("malformed cluster node address"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| unexpected_reply("malformed cluster node port"))?;
    Ok(NodeEndpoint { host, port })
}

fn parse_slot_index(val: &Value, msg: &'static str) -> RedisResult<usize> {
    let Value::Int(raw) = val else {
        return Err(unexpected_reply(msg));
    };
    let idx = usize::try_from(*raw).map_err(|_| unexpected_reply(msg))?;
    if idx >= CLUSTER_SLOTS {
        return Err(unexpected_reply("CLUSTER SLOTS range out of bounds"));
    }
    Ok(idx)
}

fn parse_primary_addr(node: Value, answering_host: &str) -> RedisResult<String> {
    let Value::Array(mut parts) = node else {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary entry"));
    };
    if parts.len() < 2 {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary entry"));
    }
    let host_raw = match parts.remove(0) {
        Value::BulkString(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Value::SimpleString(s) => s,
        Value::Nil => String::new(),
        _ => return Err(unexpected_reply("malformed CLUSTER SLOTS primary host")),
    };
    if host_raw == "?" {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster slot range has unknown primary",
        )
            .into());
    }
    let host = if host_raw.is_empty() || host_raw == "0.0.0.0" || host_raw == "::" {
        answering_host
    } else {
        host_raw.trim_start_matches('[').trim_end_matches(']')
    };
    if host.is_empty() {
        return Err(unexpected_reply("empty CLUSTER SLOTS primary host"));
    }
    let Value::Int(port_raw) = parts.remove(0) else {
        return Err(unexpected_reply("malformed CLUSTER SLOTS primary port"));
    };
    let port = u16::try_from(port_raw)
        .ok()
        .filter(|&p| p != 0)
        .ok_or_else(|| unexpected_reply("invalid CLUSTER SLOTS primary port"))?;
    Ok(format!("{host}:{port}"))
}

/// Parses `CLUSTER SLOTS` into the set of primary `host:port` keys matching `redis-rs`'s `AllMasters`
/// map keys, verifying full coverage of all 16384 slots so `clear()` never silently skips a shard.
fn parse_cluster_slot_primaries(
    slots_val: Value,
    answering_host: &str,
) -> RedisResult<HashSet<String>> {
    let Value::Array(ranges) = slots_val else {
        return Err(unexpected_reply("unexpected CLUSTER SLOTS response shape"));
    };
    let mut covered = [false; CLUSTER_SLOTS];
    let mut primaries = HashSet::new();
    for range in ranges {
        let Value::Array(mut items) = range else {
            return Err(unexpected_reply("malformed CLUSTER SLOTS range entry"));
        };
        if items.len() < 3 {
            return Err(unexpected_reply("malformed CLUSTER SLOTS range entry"));
        }
        let start = parse_slot_index(&items[0], "invalid CLUSTER SLOTS range start")?;
        let end = parse_slot_index(&items[1], "invalid CLUSTER SLOTS range end")?;
        if start > end {
            return Err(unexpected_reply("CLUSTER SLOTS range out of bounds"));
        }
        primaries.insert(parse_primary_addr(items.swap_remove(2), answering_host)?);
        covered[start..=end].fill(true);
    }
    if !covered.iter().all(|&c| c) {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster slot coverage is incomplete",
        )
            .into());
    }
    Ok(primaries)
}

async fn cluster_expected_primaries(
    conn: &mut ClusterConnection,
    primary_hint: Option<&PrimaryEndpoint>,
) -> RedisResult<HashSet<String>> {
    // Query one known primary endpoint first (1 RPC) while retaining `answering_host`.
    if let Some(hint) = primary_hint
        && let Ok(reply) = conn
            .route_command(
                redis::cmd("CLUSTER").arg("SLOTS").clone(),
                RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                    host: hint.host.clone(),
                    port: hint.port,
                }),
            )
            .await
        && let Ok(slots_val) = reply.extract_error()
    {
        return parse_cluster_slot_primaries(slots_val, &hint.host);
    }

    let reply = conn
        .route_command(
            redis::cmd("CLUSTER").arg("SLOTS").clone(),
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        )
        .await?;
    let Value::Map(entries) = reply else {
        return Err(unexpected_reply("unexpected CLUSTER SLOTS response shape"));
    };
    let mut last_err = None;
    for (addr_val, slots_val) in entries {
        let addr_str: String = redis::from_redis_value(addr_val)?;
        let answering = split_node_addr(&addr_str)?;
        match slots_val.extract_error() {
            Ok(slots_val) => return parse_cluster_slot_primaries(slots_val, answering.host),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        (
            ErrorKind::ClusterConnectionNotFound,
            "no reachable cluster primaries for CLUSTER SLOTS",
        )
            .into()
    }))
}

struct ScannedNode {
    addr: String,
    reply: Value,
}

async fn route_all_expected_masters(
    conn: &mut ClusterConnection,
    cmd: Cmd,
    expected: &HashSet<String>,
    shape_err: &'static str,
) -> RedisResult<Vec<ScannedNode>> {
    let reply = conn
        .route_command(
            cmd,
            RoutingInfo::MultiNode((MultipleNodeRoutingInfo::AllMasters, None)),
        )
        .await?;
    let Value::Map(nodes) = reply else {
        return Err(unexpected_reply(shape_err));
    };
    let mut seen = HashSet::with_capacity(nodes.len());
    let mut scanned = Vec::with_capacity(nodes.len());
    for (addr_val, resp_val) in nodes {
        let reply = resp_val.extract_error()?;
        let addr: String = redis::from_redis_value(addr_val)?;
        seen.insert(addr.clone());
        scanned.push(ScannedNode { addr, reply });
    }
    if !expected.iter().all(|addr| seen.contains(addr)) {
        return Err((
            ErrorKind::ClusterConnectionNotFound,
            "cluster primary is unreachable during clear",
        )
            .into());
    }
    Ok(scanned)
}

pub(crate) async fn clear_cluster(
    conn: &mut ClusterConnection,
    primary_hint: Option<&PrimaryEndpoint>,
    prefix: &[u8],
) -> RedisResult<()> {
    let expected = cluster_expected_primaries(conn, primary_hint).await?;

    if prefix.is_empty() {
        let _ = route_all_expected_masters(
            conn,
            redis::cmd("FLUSHDB").arg("ASYNC").clone(),
            &expected,
            "unexpected cluster FLUSHDB response shape",
        )
        .await?;
        return Ok(());
    }

    let pattern = escape_glob_prefix(prefix);
    let scanned = route_all_expected_masters(
        conn,
        build_scan_cmd(b"0", &pattern),
        &expected,
        "unexpected cluster SCAN response shape",
    )
    .await?;

    let pattern_arc: Arc<[u8]> = Arc::from(pattern);
    let permits = Arc::new(Semaphore::new(MAX_CLUSTER_BATCH_CONCURRENCY));
    let scan_futs = scanned.into_iter().map(|node| {
        let mut node_conn = conn.clone();
        let pattern = Arc::clone(&pattern_arc);
        let permits = Arc::clone(&permits);
        async move {
            let (mut cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(node.reply)?;
            unlink_cluster_keys(&node_conn, keys, &permits).await?;
            if cursor == b"0" {
                return Ok::<(), RedisError>(());
            }
            let endpoint = split_node_addr(&node.addr)?;
            let host = endpoint.host.to_owned();
            let port = endpoint.port;

            while cursor != b"0" {
                let next = {
                    let _permit = permits
                        .acquire()
                        .await
                        .expect("cluster clear semaphore is never closed");
                    node_conn
                        .route_command(
                            build_scan_cmd(&cursor, &pattern),
                            RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
                                host: host.clone(),
                                port,
                            }),
                        )
                        .await?
                }
                .extract_error()?;
                let (next_cursor, keys): (Vec<u8>, Vec<Vec<u8>>) = redis::from_redis_value(next)?;
                unlink_cluster_keys(&node_conn, keys, &permits).await?;
                cursor = next_cursor;
            }
            Ok(())
        }
    });
    stream::iter(scan_futs)
        .buffer_unordered(MAX_CLUSTER_BATCH_CONCURRENCY)
        .try_for_each(|()| async { Ok(()) })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_glob_prefix_escapes_scan_match_metacharacters() {
        struct Case {
            prefix: &'static [u8],
            want: &'static [u8],
        }
        let cases = [
            Case {
                prefix: b"sess:",
                want: b"sess:*",
            },
            Case {
                prefix: b"a*b?c[d]e\\f:",
                want: br"a\*b\?c\[d\]e\\f:*",
            },
            Case {
                prefix: b"",
                want: b"*",
            },
        ];
        for case in cases {
            assert_eq!(escape_glob_prefix(case.prefix), case.want);
        }
    }

    #[test]
    fn split_node_addr_handles_ipv4_ipv6_and_rejects_malformed() {
        let v4 = split_node_addr("127.0.0.1:6379").unwrap();
        assert_eq!(v4.host, "127.0.0.1");
        assert_eq!(v4.port, 6379);

        let v6 = split_node_addr("dead::beef:30001").unwrap();
        assert_eq!(v6.host, "dead::beef");
        assert_eq!(v6.port, 30001);

        assert!(split_node_addr("no-port").is_err());
        assert!(split_node_addr(":6379").is_err());
        assert!(split_node_addr("127.0.0.1:bad").is_err());
    }

    #[test]
    fn parse_cluster_slot_primaries_validates_full_coverage_and_hosts() {
        fn slot_range(start: i64, end: i64, host: Value, port: i64) -> Value {
            Value::Array(vec![
                Value::Int(start),
                Value::Int(end),
                Value::Array(vec![host, Value::Int(port)]),
            ])
        }

        let complete = Value::Array(vec![
            slot_range(0, 5460, Value::BulkString(b"10.0.0.1".to_vec()), 7001),
            slot_range(5461, 10922, Value::BulkString(b"0.0.0.0".to_vec()), 7002),
            slot_range(10923, 16383, Value::BulkString(b"[::1]".to_vec()), 7003),
        ]);
        let primaries = parse_cluster_slot_primaries(complete, "10.0.0.9").unwrap();
        assert_eq!(
            primaries,
            HashSet::from([
                "10.0.0.1:7001".to_owned(),
                "10.0.0.9:7002".to_owned(),
                "::1:7003".to_owned(),
            ])
        );

        let incomplete = Value::Array(vec![slot_range(
            0,
            10000,
            Value::BulkString(b"10.0.0.1".to_vec()),
            7001,
        )]);
        assert!(parse_cluster_slot_primaries(incomplete, "10.0.0.9").is_err());

        let unknown_primary = Value::Array(vec![slot_range(
            0,
            16383,
            Value::BulkString(b"?".to_vec()),
            7001,
        )]);
        assert!(parse_cluster_slot_primaries(unknown_primary, "10.0.0.9").is_err());
    }
}
