//! A body adapter that replaces byte strings while the body streams by:
//! chunked or large requests (sentinel -> secret) and answers such as SSE
//! (secret -> sentinel). A needle split across two frames is still found:
//! the adapter holds back only a tail that could be the start of a needle,
//! so ordinary data is never delayed.

use hyper::body::{Body, Bytes, Frame, SizeHint};
use std::pin::Pin;
use std::task::{Context, Poll};

pub struct Replacer {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    tail: Vec<u8>,
}

impl Replacer {
    pub fn new(pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        Self {
            pairs: pairs.into_iter().filter(|(n, _)| !n.is_empty()).collect(),
            tail: Vec::new(),
        }
    }

    fn replace_all(&self, mut data: Vec<u8>) -> Vec<u8> {
        for (n, r) in &self.pairs {
            let mut out = Vec::with_capacity(data.len());
            let mut i = 0;
            while i < data.len() {
                if data[i..].starts_with(n) {
                    out.extend_from_slice(r);
                    i += n.len();
                } else {
                    out.push(data[i]);
                    i += 1;
                }
            }
            data = out;
        }
        data
    }

    /// Bytes of `buf`'s end that are a proper prefix of some needle.
    fn held(&self, buf: &[u8]) -> usize {
        let mut best = 0;
        for (n, _) in &self.pairs {
            let max = (n.len() - 1).min(buf.len());
            for k in (best + 1..=max).rev() {
                if buf[buf.len() - k..] == n[..k] {
                    best = k;
                    break;
                }
            }
        }
        best
    }

    /// One more piece of the stream: what can be sent now.
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.tail);
        buf.extend_from_slice(data);
        let keep = self.held(&buf);
        let split = buf.len() - keep;
        self.tail = buf[split..].to_vec();
        buf.truncate(split);
        self.replace_all(buf)
    }

    /// The end of the stream: whatever was held back.
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.tail)
    }
}

pub struct ReplaceBody<B> {
    inner: B,
    rep: Replacer,
    pending: Option<Frame<Bytes>>,
    ended: bool,
}

impl<B> ReplaceBody<B> {
    pub fn new(inner: B, pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        Self { inner, rep: Replacer::new(pairs), pending: None, ended: false }
    }
}

impl<B> Body for ReplaceBody<B>
where
    B: Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let me = &mut *self;
        if let Some(f) = me.pending.take() {
            return Poll::Ready(Some(Ok(f)));
        }
        if me.ended {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut me.inner).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(d) => {
                        let out = me.rep.feed(&d);
                        if out.is_empty() {
                            continue;
                        }
                        return Poll::Ready(Some(Ok(Frame::data(Bytes::from(out)))));
                    }
                    Err(other) => {
                        // Trailers: what was held goes out first.
                        let rest = me.rep.finish();
                        if rest.is_empty() {
                            return Poll::Ready(Some(Ok(other)));
                        }
                        me.pending = Some(other);
                        return Poll::Ready(Some(Ok(Frame::data(Bytes::from(rest)))));
                    }
                },
                Poll::Ready(None) => {
                    me.ended = true;
                    let rest = me.rep.finish();
                    if rest.is_empty() {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(Frame::data(Bytes::from(rest)))));
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.pending.is_none() && self.ended
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, StreamBody};

    fn pair(a: &str, b: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![(a.as_bytes().to_vec(), b.as_bytes().to_vec())]
    }

    #[test]
    fn a_needle_split_across_pieces_is_replaced_and_plain_data_is_not_held() {
        let mut r = Replacer::new(pair("mskssec1_ABCDEF", "REAL-SECRET"));
        let mut out = r.feed(b"key=mskss");
        assert_eq!(out, b"key=");
        out.extend(r.feed(b"ec1_ABC"));
        out.extend(r.feed(b"DEF&x=1"));
        out.extend(r.finish());
        assert_eq!(out, b"key=REAL-SECRET&x=1");
        // Nothing resembling a needle: nothing is held.
        let mut r = Replacer::new(pair("mskssec1_ABCDEF", "R"));
        assert_eq!(r.feed(b"data: {\"a\":1}\n\n"), b"data: {\"a\":1}\n\n");
        // A false start is released once it turns out not to be one.
        let mut r = Replacer::new(pair("mskssec1_ABCDEF", "R"));
        let mut out = r.feed(b"mskssec");
        out.extend(r.feed(b"XYZ"));
        out.extend(r.finish());
        assert_eq!(out, b"mskssecXYZ");
        // A held start at the very end comes out at the end.
        let mut r = Replacer::new(pair("abcd", "X"));
        let mut out = r.feed(b"zzab");
        out.extend(r.finish());
        assert_eq!(out, b"zzab");
    }

    #[tokio::test]
    async fn the_body_adapter_streams_and_replaces() {
        let frames: Vec<Result<Frame<Bytes>, std::convert::Infallible>> = ["x mskss", "ec1_ABCDEF y", " tail"]
            .iter()
            .map(|s| Ok(Frame::data(Bytes::from(s.to_string()))))
            .collect();
        let body = StreamBody::new(futures_util::stream::iter(frames));
        let b = ReplaceBody::new(Box::pin(body), pair("mskssec1_ABCDEF", "REAL"));
        let all = b.collect().await.unwrap().to_bytes();
        assert_eq!(&all[..], b"x REAL y tail");
    }
}
