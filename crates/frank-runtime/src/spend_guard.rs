use std::future::Future;
use std::pin::Pin;

use frank_session::session::compaction::SpendGuard;

use crate::runtime::spend::SpendGate;

impl SpendGuard for SpendGate {
    fn refusal<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(self.refusal())
    }
}
