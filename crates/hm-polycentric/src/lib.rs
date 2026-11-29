//! The part of Polycentric's v2 protocol (`protos/polycentric/v2/*.proto` in
//! futo-org/polycentric) harbor-media needs: a post's `Media`, the event
//! envelope around it, the feed and post requests, and gRPC-web framing.
//! Field numbers match the protos; fields we do not read are omitted, and
//! protobuf decoding skips them.

use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub struct Media {
    #[prost(bytes = "vec", tag = "1")]
    pub info: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<MediaFile>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MediaFile {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(string, tag = "2")]
    pub role: String,
    #[prost(string, tag = "3")]
    pub mime_type: String,
    #[prost(string, tag = "4")]
    pub codecs: String,
    #[prost(int32, tag = "5")]
    pub width: i32,
    #[prost(int32, tag = "6")]
    pub height: i32,
    #[prost(int64, tag = "7")]
    pub duration_ms: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Post {
    #[prost(string, tag = "1")]
    pub text: String,
    #[prost(message, optional, tag = "8")]
    pub media: Option<Media>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Content {
    #[prost(message, optional, tag = "2")]
    pub post: Option<Post>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PublicKey {
    #[prost(int32, tag = "1")]
    pub key_type: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub key: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct EventKey {
    #[prost(int32, tag = "1")]
    pub collection: i32,
    #[prost(string, tag = "2")]
    pub identity: String,
    #[prost(message, optional, tag = "3")]
    pub signed_by: Option<PublicKey>,
    #[prost(uint64, tag = "4")]
    pub sequence: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Event {
    #[prost(message, optional, tag = "1")]
    pub key: Option<EventKey>,
    #[prost(uint64, tag = "7")]
    pub created_at: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct SignedEvent {
    #[prost(bytes = "vec", tag = "1")]
    pub signature: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub event_bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SerializedContent {
    #[prost(bytes = "vec", tag = "1")]
    pub content_bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct EventBundle {
    #[prost(message, optional, tag = "1")]
    pub signed_event: Option<SignedEvent>,
    #[prost(message, optional, tag = "2")]
    pub serialized_content: Option<SerializedContent>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PageParams {
    #[prost(int32, optional, tag = "1")]
    pub limit: Option<i32>,
    #[prost(string, optional, tag = "2")]
    pub backward_token: Option<String>,
    /// The previous page's `end_cursor`: the page after it.
    #[prost(string, optional, tag = "3")]
    pub forward_token: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PageInfo {
    #[prost(string, tag = "1")]
    pub start_cursor: String,
    #[prost(string, tag = "2")]
    pub end_cursor: String,
    #[prost(bool, tag = "3")]
    pub has_previous_page: bool,
    #[prost(bool, tag = "4")]
    pub has_next_page: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetExploreFeedRequest {
    #[prost(message, optional, tag = "2")]
    pub page_params: Option<PageParams>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetFeedResponse {
    #[prost(message, repeated, tag = "1")]
    pub event_bundles: Vec<EventBundle>,
    #[prost(message, optional, tag = "3")]
    pub page_info: Option<PageInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetPostRequest {
    #[prost(string, tag = "1")]
    pub identity: String,
    #[prost(uint64, tag = "2")]
    pub sequence: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetPostResponse {
    #[prost(message, repeated, tag = "1")]
    pub candidates: Vec<EventBundle>,
}

pub const EXPLORE_FEED: &str = "/polycentric.v2.FeedsService/GetExploreFeed";
pub const GET_POST: &str = "/polycentric.v2.FeedsService/GetPost";

/// A media post read from an event bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaPost {
    pub identity: String,
    pub sequence: u64,
    /// The signing key (Ed25519 public key bytes).
    pub author_key: Vec<u8>,
    pub created_at: u64,
    pub text: String,
    pub media: Media,
}

/// The media post in `bundle`, if it is a FEED post carrying `Media`.
pub fn media_post(bundle: &EventBundle) -> Option<MediaPost> {
    let signed = bundle.signed_event.as_ref()?;
    let event = Event::decode(signed.event_bytes.as_slice()).ok()?;
    let key = event.key?;
    if key.collection != 2 {
        return None;
    }
    let content = Content::decode(bundle.serialized_content.as_ref()?.content_bytes.as_slice()).ok()?;
    let post = content.post?;
    let media = post.media?;
    Some(MediaPost {
        identity: key.identity,
        sequence: key.sequence,
        author_key: key.signed_by.map(|k| k.key).unwrap_or_default(),
        created_at: event.created_at,
        text: post.text,
        media,
    })
}

/// Frames a request message for gRPC-web (`application/grpc-web+proto`).
pub fn grpc_web_request(message: &impl Message) -> Vec<u8> {
    let body = message.encode_to_vec();
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(0);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// The first data frame of a gRPC-web response body (trailer frames have bit 7 set).
pub fn grpc_web_message(body: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    while at + 5 <= body.len() {
        let flags = body[at];
        let len = u32::from_be_bytes(body[at + 1..at + 5].try_into().ok()?) as usize;
        let frame = body.get(at + 5..at + 5 + len)?;
        if flags & 0x80 == 0 {
            return Some(frame);
        }
        at += 5 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_bundle_yields_its_media() {
        let media = Media { info: b"d4:infoe".to_vec(), files: vec![MediaFile { path: "clip.mp4".into(), role: "original".into(), ..Default::default() }] };
        let content = Content { post: Some(Post { text: "hi".into(), media: Some(media.clone()) }) };
        let event = Event { key: Some(EventKey { collection: 2, identity: "abc".into(), signed_by: Some(PublicKey { key_type: 0, key: vec![1; 32] }), sequence: 3 }), created_at: 7 };
        let bundle = EventBundle {
            signed_event: Some(SignedEvent { signature: vec![0; 64], event_bytes: event.encode_to_vec() }),
            serialized_content: Some(SerializedContent { content_bytes: content.encode_to_vec() }),
        };
        let post = media_post(&bundle).unwrap();
        assert_eq!((post.identity.as_str(), post.sequence, post.media), ("abc", 3, media));
        let framed = grpc_web_request(&GetPostRequest { identity: "abc".into(), sequence: 3 });
        assert_eq!(grpc_web_message(&framed), Some(&framed[5..]));
    }
}
