//! BitTorrent over WebRTC data channels: each channel labeled
//! `bt:<infohash hex>` carries one torrent's wire protocol, so one session
//! per remote node serves every torrent it shares with us.

use std::sync::Arc;

use bytes::Bytes;
use hm_core::metainfo;
use tokio::sync::Notify;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;

use crate::node::{Node, Out};
use crate::webrtc_direct::{ChannelHandler, SessionInfo};

pub const LABEL_PREFIX: &str = "bt:";
/// Largest message sent on a channel; every browser accepts this size.
const MAX_MESSAGE: usize = 64 * 1024;
/// Bytes buffered in the channel before writing waits.
const BUFFER_HIGH: usize = 1 << 20;
const BUFFER_LOW: usize = 256 << 10;

/// Serves BitTorrent data channels for the node's torrents.
pub fn channel_handler(node: Node) -> ChannelHandler {
    Arc::new(move |channel: Arc<RTCDataChannel>, session: SessionInfo| {
        let node = node.clone();
        let Some(infohash) = channel.label().strip_prefix(LABEL_PREFIX).and_then(metainfo::parse_hex::<32>) else {
            tokio::spawn(async move {
                let _ = channel.close().await;
            });
            return;
        };
        if node.view(&infohash).is_none() {
            tokio::spawn(async move {
                let _ = channel.close().await;
            });
            return;
        }
        serve(node, channel, infohash, format!("rtc:{}", session.session));
    })
}

fn serve(node: Node, channel: Arc<RTCDataChannel>, infohash: hm_core::merkle::Hash, label: String) {
    let (reader, mut writer) = node.connect(infohash, label);
    let reader = Arc::new(reader);
    let data_reader = reader.clone();
    let data_channel = channel.clone();
    // The channel awaits each handler before reading the next message, so waiting here paces the remote.
    channel.on_message(Box::new(move |message: DataChannelMessage| {
        let (reader, channel) = (data_reader.clone(), data_channel.clone());
        Box::pin(async move {
            if !message.is_string && !reader.push(message.data).await {
                let _ = channel.close().await;
            }
        })
    }));
    let close_reader = reader.clone();
    channel.on_close(Box::new(move || {
        close_reader.closed();
        Box::pin(async {})
    }));
    let low = Arc::new(Notify::new());
    let notify = low.clone();
    let channel_for_low = channel.clone();
    tokio::spawn(async move {
        channel_for_low.set_buffered_amount_low_threshold(BUFFER_LOW).await;
        channel_for_low
            .on_buffered_amount_low(Box::new(move || {
                notify.notify_one();
                Box::pin(async {})
            }))
            .await;
    });
    tokio::spawn(async move {
        let abort = writer.abort_signal();
        loop {
            let out = tokio::select! {
                out = writer.rx.recv() => out,
                _ = abort.aborted() => None,
            };
            let Some(out) = out else { break };
            match out {
                Out::Data(bytes) => {
                    let mut ok = true;
                    for chunk in bytes.chunks(MAX_MESSAGE) {
                        while channel.buffered_amount().await > BUFFER_HIGH {
                            tokio::select! {
                                _ = low.notified() => {}
                                _ = abort.aborted() => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if !ok {
                            break;
                        }
                        if channel.send(&Bytes::copy_from_slice(chunk)).await.is_err() {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                    writer.written(bytes.len());
                }
                Out::Close => break,
            }
        }
        let _ = channel.close().await;
        reader.closed();
    });
}
