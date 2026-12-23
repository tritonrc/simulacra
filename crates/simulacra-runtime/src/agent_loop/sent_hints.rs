//! The request hints this loop has already sent (S074).

use simulacra_types::{Message, ProviderContentBlock};

/// Each hint with the reply it led to.
///
/// A model that binds its reasoning to the exact request that produced it
/// rejects or forgets that reasoning when an earlier hint goes missing, so
/// later requests carry every earlier hint right before its reply.
#[derive(Default)]
pub(super) struct SentHints(Vec<(Message, Reply)>);

/// What identifies a reply wherever compaction leaves it: the provider's call
/// ids and signed blocks. Text does not, since two replies can say the same.
#[derive(PartialEq)]
struct Reply {
    call_ids: Vec<String>,
    provider_content: Vec<ProviderContentBlock>,
}

impl Reply {
    fn of(message: &Message) -> Option<Self> {
        let reply = Self {
            call_ids: message.tool_calls.iter().map(|c| c.id.clone()).collect(),
            provider_content: message.provider_content.clone(),
        };
        (!reply.call_ids.is_empty() || !reply.provider_content.is_empty()).then_some(reply)
    }
}

impl SentHints {
    /// A plain text reply has no identity, so its hint is not kept.
    pub fn record(&mut self, hint: Message, reply: &Message) {
        self.0.extend(Reply::of(reply).map(|reply| (hint, reply)));
    }

    /// Put earlier hints back, and forget those whose reply is gone.
    pub fn restore(&mut self, request: &mut Vec<Message>) {
        if self.0.is_empty() {
            return;
        }
        let replies: Vec<_> = request.iter().map(Reply::of).collect();
        let mut places = Vec::new();
        self.0.retain(|(hint, reply)| {
            let place = replies.iter().rposition(|r| r.as_ref() == Some(reply));
            places.extend(place.map(|place| (place, hint.clone())));
            place.is_some()
        });
        places.sort_by_key(|(place, _)| *place);
        // Last first, so an insertion never moves a place still to be used.
        for (place, hint) in places.into_iter().rev() {
            request.insert(place, hint);
        }
    }
}
