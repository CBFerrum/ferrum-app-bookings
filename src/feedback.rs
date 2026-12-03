//! Feedback after a completed booking, through the connector `bookings_forms`: the guest is asked once by a Forms
//! survey (the service's, else Booking Settings'), and the score that comes back by Forms' event is kept on the
//! booking. Completing a booking never fails for the survey.

use async_trait::async_trait;
use ferrum_domain::util::{id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "bookings_forms";
pub(crate) const SEND: &str = "forms.form.send_survey";

/// On Booking, in the connector's scope: a booking just completed asks its guest for feedback.
pub struct Feedback;

#[async_trait]
impl DocHook for Feedback {
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        // Only the move to Completed: a no-show is never asked, and a second save asks nothing.
        if s(doc, "status") != Some("Completed") || old.and_then(|o| s(o, "status")) == Some("Completed") {
            return Ok(());
        }
        let Some(email) = s(doc, "guest_email").filter(|e| !e.trim().is_empty()) else { return Ok(()) };
        let Some(booking) = id(doc, "id") else { return Ok(()) };
        let sctx = sys(hc.ctx);
        let own = match id(doc, "service") {
            Some(svc) => id(&hc.kernel.get_tx(&sctx, hc.tx, "BookingService", svc, false).await?, "bfo_feedback_form"),
            None => None,
        };
        let form = match own {
            Some(f) => Some(f),
            None => hc.kernel.find_tx(&sctx, hc.tx, "BookingSettings", &[], None, 1).await?.first().and_then(|st| id(st, "bfo_feedback_form")),
        };
        let Some(form) = form else { return Ok(()) };
        let key = format!("feedback:{booking}");
        let params = json!({"event_key": key, "recipient_email": email, "recipient_name": doc.get("guest_name"), "language": doc.get("guest_language"),
            "subject_entity": "Booking", "subject_id": booking.to_string()});
        let inv = Invocation::new(SEND, json!({"id": form, "params": params})).key(key);
        match hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, &sctx, hc.tx, &inv).await {
            Ok(_) => Ok(()),
            Err(e @ Error::Retryable(_)) => Err(e),
            Err(e) => {
                tracing::warn!(%booking, "the feedback survey was not sent: {e}");
                Ok(())
            }
        }
    }
}

/// Forms' word that a survey about a booking was answered: its score kept on the booking, once per event, never
/// going back to an older revision.
pub struct Score;

#[async_trait]
impl EventSink for Score {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != "forms.survey_answered" || ev.payload.get("subject_entity").and_then(Value::as_str) != Some("Booking") {
            return Ok(());
        }
        let p = &ev.payload;
        let (Some(booking), Some(revision)) =
            (p.get("subject_id").and_then(Value::as_str).and_then(|b| b.parse::<Uuid>().ok()), p.get("revision").and_then(Value::as_i64))
        else {
            return Ok(());
        };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if schema.entity("Booking").is_none_or(|b| b.field("bfo_score").is_none()) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, "bookings.survey", ev.id).await? {
            tx.commit().await?;
            return Ok(());
        }
        let b = match k.get_tx(&ctx, &mut tx, "Booking", booking, true).await {
            Ok(b) => b,
            Err(Error::NotFound(_)) => {
                tx.commit().await?;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if b.get("bfo_revision").and_then(Value::as_i64).is_some_and(|r| r >= revision) {
            tx.commit().await?;
            return Ok(());
        }
        let v = crate::obj(json!({"bfo_score": p.get("metric_score"), "bfo_metric": p.get("metric"), "bfo_revision": revision}));
        k.set_values_tx(&ctx, &mut tx, "Booking", booking, v).await?;
        tx.commit().await?;
        Ok(())
    }
}
