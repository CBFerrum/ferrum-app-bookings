//! The public booking page's endpoints, `/api/site/{tenant}/bookings/...` (the same routes answer
//! signed-in users at `/api/app/bookings/...`). Guests choose a service, a time, seats and their
//! details — never prices, staff assignments or statuses: every request is validated here and
//! acts with the system context through the same hooks as staff bookings. Guests reach their own
//! booking with the unguessable token they got (only its hash is stored); staff calendar feeds use
//! HMAC-signed links. Unknown, expired and forbidden all answer the same 404.

use crate::booking::{self, ACTIVE};
use crate::calendar::{self, ServiceInfo};
use crate::notify::{self, booking_event};
use crate::settings::{self, Settings};
use crate::{doc_id, ics, int, obj, series, slots, time, token, ts, when};
use async_trait::async_trait;
use chrono::Utc;
use chrono_tz::Tz;
use ferrum_domain::util::{d, id, money, rows, s, sys};
use ferrum_kernel::{Ctx, Doc, Error, FieldError, HookCtx, Kernel, Result, Site, SiteRequest, SiteResponse, Tx, with_retry};
use serde_json::{Map, Value, json};
use std::time::Duration as StdDuration;
use uuid::Uuid;

const MAX_BODY: usize = 64 * 1024;
/// Booking, rescheduling and cancelling per address and workspace, per window.
const WRITES_PER_WINDOW: u32 = 30;
const WINDOW: StdDuration = StdDuration::from_secs(600);

pub struct BookingSite;

#[async_trait]
impl Site for BookingSite {
    fn max_body(&self) -> usize {
        MAX_BODY
    }

    async fn handle(&self, k: &Kernel, req: SiteRequest) -> Result<SiteResponse> {
        let schema = match &req.user {
            Some(u) => u.schema.clone(),
            None => k.registry.schema(req.tenant).await?,
        };
        let mut ctx = Ctx::system(req.tenant, schema);
        ctx.request_id = format!("bookings-{}", Uuid::now_v7());
        let path: Vec<&str> = req.path.split('/').filter(|p| !p.is_empty()).collect();
        let (status, body) = match (req.method.as_str(), path.as_slice()) {
            ("GET", ["feeds", file]) => return feed(k, &ctx, &req, file).await,
            ("GET", ["manage", tok, "booking.ics"]) => return download(k, &ctx, tok).await,
            ("GET", ["services"]) => (200, services(k, &ctx).await?),
            ("GET", ["slots"]) => (200, open_slots(k, &ctx, &req).await?),
            ("POST", ["book"]) => {
                throttle(k, req.tenant, &req.client_ip).await?;
                book(k, &ctx, req.user.as_ref(), &body_of(&req)?).await?
            }
            ("GET", ["manage", tok]) => (200, manage(k, &ctx, req.user.as_ref(), tok).await?),
            ("GET", ["manage", tok, "packages"]) => (200, pay(k, &ctx, req.user.as_ref(), tok, Pay::Options).await?),
            ("POST", ["manage", tok, "pay_from_package"]) => {
                throttle(k, req.tenant, &req.client_ip).await?;
                (200, pay(k, &ctx, req.user.as_ref(), tok, Pay::Package(Value::Object(body_of(&req)?))).await?)
            }
            ("POST", ["manage", tok, "pay_with_gift_card"]) => {
                throttle(k, req.tenant, &req.client_ip).await?;
                (200, pay(k, &ctx, req.user.as_ref(), tok, Pay::Card(Value::Object(body_of(&req)?))).await?)
            }
            ("GET", ["manage", tok, "slots"]) => (200, manage_slots(k, &ctx, &req, tok).await?),
            ("POST", ["manage", tok, "cancel"]) => {
                throttle(k, req.tenant, &req.client_ip).await?;
                let body = body_of(&req)?;
                (200, change(k, &ctx, req.user.as_ref(), tok, Change::Cancel(body.get("reason").and_then(Value::as_str).map(str::to_string))).await?)
            }
            ("POST", ["manage", tok, "reschedule"]) => {
                throttle(k, req.tenant, &req.client_ip).await?;
                let m = booking::parse_move(&Value::Object(body_of(&req)?))?;
                (200, change(k, &ctx, req.user.as_ref(), tok, Change::Move(m)).await?)
            }
            _ => return Err(Error::NotFound("page".into())),
        };
        let mut resp = SiteResponse::json(status, &body);
        resp.headers.push(("cache-control".into(), "no-store".into()));
        Ok(resp)
    }
}

/// A fixed-window limit per caller address and workspace on the requests that write, shared by
/// every replica (the server already limits every public request; booking slots deserve a
/// tighter budget).
async fn throttle(k: &Kernel, tenant: Uuid, ip: &str) -> Result<()> {
    k.rate_limit(&format!("bookings|{tenant}|{ip}"), WINDOW, WRITES_PER_WINDOW, "too many booking requests from this address; try again in a few minutes").await
}

fn body_of(req: &SiteRequest) -> Result<Map<String, Value>> {
    if req.body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    if req.body.len() > MAX_BODY {
        return Err(Error::invalid("request body larger than 64 KB"));
    }
    match serde_json::from_slice::<Value>(&req.body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Error::invalid("the request body must be a JSON object")),
    }
}

fn query<'a>(req: &'a SiteRequest, key: &str) -> Option<&'a str> {
    req.query.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty())
}

/// The settings, when the public page is open; 404 otherwise.
async fn open_page(tx: &mut Tx, tenant: Uuid) -> Result<Settings> {
    let st = settings::load(tx, tenant).await?;
    if st.public_page { Ok(st) } else { Err(Error::NotFound("page".into())) }
}

fn workspace_zone(ctx: &Ctx) -> Tz {
    calendar::zone(&ctx.schema.timezone).unwrap_or(Tz::UTC)
}

/// An active service with someone to provide it, or 404.
async fn bookable(tx: &mut Tx, tenant: Uuid, raw: Option<&str>) -> Result<ServiceInfo> {
    let sid: Uuid = raw.and_then(|v| v.parse().ok()).ok_or_else(|| Error::NotFound("service".into()))?;
    calendar::service(tx, tenant, sid).await?.filter(|s| s.active && !s.staff.is_empty()).ok_or_else(|| Error::NotFound("service".into()))
}

async fn currency(tx: &mut Tx, tenant: Uuid, company: Option<Uuid>) -> Result<Option<String>> {
    let Some(c) = company else { return Ok(None) };
    Ok(sqlx::query_scalar(
        "select cur.code from e_company c join e_currency cur on cur.tenant_id = c.tenant_id and cur.id = c.default_currency where c.tenant_id = $1 and c.id = $2",
    )
    .bind(tenant)
    .bind(c)
    .fetch_optional(&mut **tx)
    .await?
    .flatten())
}

/// `GET /services`: what can be booked, by whom, and what will be asked.
async fn services(k: &Kernel, ctx: &Ctx) -> Result<Value> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let st = open_page(&mut tx, ctx.tenant).await?;
    let all = calendar::active_services(&mut tx, ctx.tenant).await?;
    let mut ids: Vec<Uuid> = all.iter().flat_map(|s| s.staff.iter().copied()).collect();
    ids.sort();
    ids.dedup();
    let staff = calendar::staff(&mut tx, ctx.tenant, &ids).await?;
    let code = currency(&mut tx, ctx.tenant, st.company).await?;
    let places = calendar::locations(&mut tx, ctx.tenant).await?;
    // The brand the settings name (S4's Brand); without one the page wears the one its address gives.
    let (brand, workspace): (Option<Uuid>, String) =
        sqlx::query_as("select (select brand from e_booking_settings where tenant_id = t.id limit 1), t.slug from tenant t where t.id = $1")
            .bind(ctx.tenant)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    let brand = match brand {
        Some(b) => k.brand_by_id(ctx.tenant, b).await?.map(|b| b.boot(&workspace)),
        None => None,
    };
    let list: Vec<Value> = all
        .iter()
        .filter_map(|svc| {
            let people: Vec<Value> = svc
                .staff
                .iter()
                .filter_map(|sid| staff.iter().find(|s| s.id == *sid && s.active))
                .map(|s| json!({"id": s.id, "name": s.name, "bio": s.bio, "location": s.location}))
                .collect();
            (!people.is_empty()).then(|| {
                json!({
                    "id": svc.id,
                    "name": svc.name,
                    "description": svc.description,
                    "duration_minutes": svc.duration,
                    "seats": svc.capacity,
                    "price": money(svc.price),
                    // How many in a row a guest may book: a free service the business lets them repeat.
                    "repeats": guest_repeats(svc),
                    "location_type": svc.location_type,
                    // Video links and phone numbers go to booked guests only.
                    "location": if svc.location_type == "In Person" { svc.location.clone() } else { None },
                    "staff": people,
                    // Where it is offered, among the active locations; empty when the workspace has none.
                    "locations": places.iter().filter(|l| svc.locations.is_empty() || svc.locations.contains(&l.id)).map(|l| l.id).collect::<Vec<_>>(),
                    "questions": svc.questions.iter().map(|q| json!({"question": q.question, "type": q.answer_type, "options": q.options, "required": q.required})).collect::<Vec<_>>(),
                })
            })
        })
        .collect();
    let locations: Vec<Value> =
        places.iter().map(|l| json!({"id": l.id, "name": l.name, "address": l.address, "time_zone": l.zone.map(|z| z.name().to_string())})).collect();
    Ok(json!({"time_zone": ctx.schema.timezone, "currency": code, "locations": locations, "services": list, "brand": brand}))
}

/// How many in a row a guest may book `svc` from the page: a free service its business lets them
/// repeat, up to what it says (a paid one is booked one at a time: its deposit is the first's).
fn guest_repeats(svc: &ServiceInfo) -> i64 {
    if svc.price.is_zero() && svc.guest_repeats >= 2 { svc.guest_repeats.min(52) } else { 0 }
}

/// `GET /slots?service=&from=&to=&time_zone=&staff=&seats=&waitlist=1`: with `waitlist`, a full
/// class is listed too, marked `full`, for a page that offers its waitlist.
async fn open_slots(k: &Kernel, ctx: &Ctx, req: &SiteRequest) -> Result<Value> {
    let mut q = slots::parse(|key| query(req, key).map(str::to_string), workspace_zone(ctx))?;
    let asked = query(req, "location").map(|v| v.parse::<Uuid>().map_err(|_| Error::field("location", "is not a location id"))).transpose()?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let st = open_page(&mut tx, ctx.tenant).await?;
    let svc = bookable(&mut tx, ctx.tenant, query(req, "service")).await?;
    q.place = calendar::place(&mut tx, ctx.tenant, &svc, asked, q.staff).await.map_err(crate::setup::as_location)?;
    let st = st.for_service(&svc);
    let waitlist = matches!(query(req, "waitlist"), Some("1" | "true"));
    let out = slots::find(&mut tx, ctx.tenant, &svc, &st, &q, st.public_rules(Utc::now()), None, waitlist).await?;
    tx.commit().await?;
    Ok(out)
}

fn text(body: &Map<String, Value>, key: &str, max: usize, errors: &mut Vec<FieldError>) -> Option<String> {
    let v = match body.get(key) {
        None | Some(Value::Null) => return None,
        Some(Value::String(v)) => v.trim().to_string(),
        Some(_) => {
            errors.push(FieldError::new(key, "must be text"));
            return None;
        }
    };
    if v.chars().count() > max {
        errors.push(FieldError::new(key, format!("at most {max} characters")));
        return None;
    }
    Some(v).filter(|v| !v.is_empty())
}

/// Intake answers checked against the service's questions: required ones present, numbers,
/// yes/no and choices valid, nothing unknown. Rows in question order.
fn answers(svc: &ServiceInfo, raw: Option<&Value>) -> Result<Vec<Value>> {
    let mut given: Vec<(String, String)> = Vec::new();
    let as_text = |v: &Value| match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "Yes".into() } else { "No".into() }),
        _ => None,
    };
    match raw {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (q, a) in m {
                given.push((q.trim().to_string(), as_text(a).ok_or_else(|| Error::field("answers", format!("{q}: answer with text")))?));
            }
        }
        Some(Value::Array(list)) => {
            for row in list {
                let q = row.get("question").and_then(Value::as_str).ok_or_else(|| Error::field("answers", "each answer needs its question"))?;
                let a = row.get("answer").and_then(as_text).unwrap_or_default();
                given.push((q.trim().to_string(), a));
            }
        }
        Some(_) => return Err(Error::field("answers", "send {question: answer} or [{question, answer}]")),
    }
    let mut errors = Vec::new();
    for (q, _) in &given {
        if !svc.questions.iter().any(|x| x.question.eq_ignore_ascii_case(q)) {
            errors.push(FieldError::new("answers", format!("{q}: not a question of this service")));
        }
    }
    let mut out = Vec::new();
    for q in &svc.questions {
        let answer = given.iter().find(|(x, _)| x.eq_ignore_ascii_case(&q.question)).map(|(_, a)| a.clone()).filter(|a| !a.is_empty());
        let Some(a) = answer else {
            if q.required {
                errors.push(FieldError::new("answers", format!("{}: an answer is required", q.question)));
            }
            continue;
        };
        let checked = match q.answer_type.as_str() {
            "Number" => a.parse::<rust_decimal::Decimal>().map(|n| n.normalize().to_string()).map_err(|_| "must be a number"),
            "Yes/No" => match a.to_lowercase().as_str() {
                "yes" | "true" | "1" => Ok("Yes".to_string()),
                "no" | "false" | "0" => Ok("No".to_string()),
                _ => Err("answer Yes or No"),
            },
            "Choice" => q.options.iter().find(|o| o.eq_ignore_ascii_case(&a)).cloned().ok_or("choose one of the options"),
            "Long Text" if a.chars().count() > 2000 => Err("at most 2000 characters"),
            "Long Text" => Ok(a),
            _ if a.chars().count() > 500 => Err("at most 500 characters"),
            _ => Ok(a.replace(['\r', '\n'], " ")),
        };
        match checked {
            Ok(v) => out.push(json!({"question": q.question, "answer": v})),
            Err(m) => errors.push(FieldError::new("answers", format!("{}: {m}", q.question))),
        }
    }
    if errors.is_empty() { Ok(out) } else { Err(Error::Validation(errors)) }
}

/// A language tag as a person writes one (`en`, `hi`, `pt-BR`): letters and digits in short parts split by hyphens.
fn language_tag(l: &str) -> bool {
    let mut parts = l.split('-');
    parts.next().is_some_and(|p| (2..=3).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphabetic()))
        && parts.all(|p| (2..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// A signed-in customer of the portal making the request: their address is proven by their sign-in.
fn customer_of(user: Option<&Ctx>) -> Option<&Ctx> {
    user.filter(|u| u.outside && !u.email.trim().is_empty())
}

/// How a booking is paid from what its client holds (S3-9): what can pay it, from a package, with a gift card.
enum Pay {
    Options,
    Package(Value),
    Card(Value),
}

/// `pay_with` of a booking: `{account}` (a signed-in client's package) or `{gift_card: {code, pin}}`; and who pays: the
/// signed-in client for a package (anyone else is refused), the client or the guest for a card.
fn pay_with(body: &Map<String, Value>, ctx: &Ctx, user: Option<&Ctx>) -> Result<Option<(Pay, Ctx)>> {
    let what = match body.get("pay_with") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) if v.get("account").is_some() => Pay::Package(json!({"account": v["account"]})),
        Some(v) if v.get("gift_card").is_some_and(Value::is_object) => Pay::Card(v["gift_card"].clone()),
        Some(_) => return Err(Error::Validation(vec![FieldError::new("pay_with", "is {account} or {gift_card: {code, pin}}")])),
    };
    let payer = match (&what, customer_of(user)) {
        (_, Some(u)) => u.clone(),
        (Pay::Card(_), None) => ctx.clone(),
        _ => return Err(Error::Forbidden("sign in to pay with a package".into())),
    };
    Ok(Some((what, payer)))
}

/// The matching function of `packages.rs` on booking `b`, as `who`, in `tx`.
async fn pay_in(k: &Kernel, who: &Ctx, tx: &mut Tx, b: &Doc, what: &Pay) -> Result<Value> {
    let entity = who.schema.entity("Booking").cloned().ok_or_else(|| Error::internal("no Booking in the schema"))?;
    let mut hc = HookCtx { kernel: k, ctx: who, tx, entity: &entity };
    match what {
        Pay::Options => crate::packages::options(&mut hc, b).await,
        Pay::Package(p) => crate::packages::pay_from_package(&mut hc, b, p).await,
        Pay::Card(p) => crate::packages::pay_with_gift_card(&mut hc, b, p).await,
    }
}

/// `GET /manage/{token}/packages`, `POST /manage/{token}/pay_from_package {account}` and `/pay_with_gift_card {code,
/// pin}`: the booking's page pays it as `Booking`'s actions of the same names do; a package only for a signed-in client.
async fn pay(k: &Kernel, ctx: &Ctx, user: Option<&Ctx>, tok: &str, what: Pay) -> Result<Value> {
    let who = match (&what, customer_of(user)) {
        (_, Some(u)) => u.clone(),
        (Pay::Card(_), None) => ctx.clone(),
        _ => return Err(Error::Forbidden("sign in to pay with a package".into())),
    };
    with_retry(|| async {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let (st, b) = by_token(k, ctx, &mut tx, tok, true).await?;
        let answer = pay_in(k, &who, &mut tx, &b, &what).await?;
        let after = k.get_tx(ctx, &mut tx, "Booking", doc_id(&b)?, false).await?;
        let root = settings::site_root(&mut tx, ctx.tenant).await?;
        let view = guest_view(k, ctx, &mut tx, &after, &st, &root, tok, true).await?;
        tx.commit().await?;
        Ok(json!({"paid": answer, "booking": view}))
    })
    .await
}

/// `POST /book`: a guest's booking. Returns it with its self-service token. A signed-in client of the portal books as
/// their own customer, and may pay with their package at once (`pay_with`); anyone may pay with a gift card.
async fn book(k: &Kernel, ctx: &Ctx, user: Option<&Ctx>, body: &Map<String, Value>) -> Result<(u16, Value)> {
    // A form field people never see: whatever fills it is a bot, answered like a person.
    if body.get("website").is_some_and(|v| !v.is_null() && v.as_str() != Some("")) {
        return Ok((201, json!({"status": "received"})));
    }
    let mut errors = Vec::new();
    let name = text(body, "name", 200, &mut errors);
    let email = text(body, "email", 254, &mut errors);
    let phone = text(body, "phone", 40, &mut errors);
    let notes = text(body, "notes", 2000, &mut errors);
    let zone = text(body, "time_zone", 64, &mut errors);
    // The language the page was shown in: a tag from a browser that is odd is dropped, never a refusal.
    let language = text(body, "language", 20, &mut errors).filter(|l| language_tag(l));
    let start = text(body, "start_time", 64, &mut errors);
    if name.is_none() {
        errors.push(FieldError::new("name", "is required"));
    }
    if email.is_none() {
        errors.push(FieldError::new("email", "is required"));
    }
    if start.is_none() {
        errors.push(FieldError::new("start_time", "is required"));
    }
    if zone.as_deref().is_some_and(|z| calendar::zone(z).is_none()) {
        errors.push(FieldError::new("time_zone", "is not an IANA time zone (e.g. Europe/Paris)"));
    }
    let staff = match body.get("staff") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if v.trim().is_empty() || v.trim().eq_ignore_ascii_case("any") => None,
        Some(Value::String(v)) => match v.trim().parse::<Uuid>() {
            Ok(u) => Some(u),
            Err(_) => {
                errors.push(FieldError::new("staff", "is not a staff id"));
                None
            }
        },
        Some(_) => {
            errors.push(FieldError::new("staff", "is not a staff id"));
            None
        }
    };
    let location = match body.get("location") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if v.trim().is_empty() => None,
        Some(Value::String(v)) => match v.trim().parse::<Uuid>() {
            Ok(u) => Some(u),
            Err(_) => {
                errors.push(FieldError::new("location", "is not a location id"));
                None
            }
        },
        Some(_) => {
            errors.push(FieldError::new("location", "is not a location id"));
            None
        }
    };
    let seats = match body.get("seats") {
        None | Some(Value::Null) => 1,
        Some(v) => match v.as_i64().or_else(|| v.as_str().and_then(|x| x.trim().parse().ok())) {
            Some(n) if (1..=1000).contains(&n) => n,
            _ => {
                errors.push(FieldError::new("seats", "must be a whole number from 1"));
                1
            }
        },
    };
    if !errors.is_empty() {
        return Err(Error::Validation(errors));
    }
    // A series (`repeat_every`, `repeat_count`, this booking included): booked whole or not at all.
    let repeat = match body.get("repeat_every").and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()) {
        None => None,
        Some(every) => match body.get("repeat_count").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|x| x.trim().parse().ok()))) {
            Some(n) if n >= 2 => Some((every.to_string(), n)),
            _ => return Err(Error::Validation(vec![FieldError::new("repeat_count", "must be 2 or more, this booking included")])),
        },
    };
    let waitlist = body.get("waitlist").and_then(Value::as_bool).unwrap_or(false);
    let service = body.get("service").and_then(Value::as_str).map(str::to_string);
    let paying = pay_with(body, ctx, user)?;
    let signed_in = customer_of(user).is_some();
    let view = with_retry(|| async {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let st = open_page(&mut tx, ctx.tenant).await?;
        // A signed-in client books as the customer ERP knows by the address they signed in with.
        let customer = match customer_of(user) {
            Some(u) => {
                let company = booking::company_for(&mut tx, ctx.tenant, &Doc::new()).await?;
                booking::signed_in_customer(k, u, &mut tx, company).await?
            }
            None => None,
        };
        let svc = bookable(&mut tx, ctx.tenant, service.as_deref()).await?;
        if let Some((_, count)) = &repeat {
            let most = guest_repeats(&svc);
            if most < 2 || waitlist {
                return Err(Error::Validation(vec![FieldError::new("repeat_every", "this service is booked one at a time")]));
            }
            if *count > most {
                return Err(Error::Validation(vec![FieldError::new("repeat_count", format!("can be at most {most}, this booking included"))]));
            }
        }
        let rows = answers(&svc, body.get("answers"))?;
        let input = obj(json!({
            "service": svc.id.to_string(),
            "start_time": start,
            "staff": staff.map(|u| u.to_string()),
            "booking_location": location.map(|u| u.to_string()),
            "seats": seats,
            "source": "Public",
            "join_waitlist": waitlist,
            "guest_name": name,
            "guest_email": email,
            "guest_phone": phone,
            "guest_time_zone": zone.clone().unwrap_or_else(|| ctx.schema.timezone.clone()),
            "guest_language": language,
            "notes": notes,
            "answers": rows,
            "customer": customer.map(|c| c.to_string()),
        }));
        let doc = k.insert_tx(ctx, &mut tx, "Booking", input).await.map_err(crate::setup::as_location)?;
        let series = match &repeat {
            Some((every, count)) => Some(series::repeat_in(k, ctx, &mut tx, &doc, &json!({"every": every, "count": count})).await?),
            None => None,
        };
        // The later dates were booked by the guest too, from the page, as the first was.
        for later in series.as_ref().and_then(|s| s["booked"].as_array()).into_iter().flatten() {
            if let Some(id) = later["id"].as_str().and_then(|v| v.parse::<Uuid>().ok()) {
                k.set_values_tx(&sys(ctx), &mut tx, "Booking", id, obj(json!({"source": "Public"}))).await?;
            }
        }
        // As saved, with what its hooks added (a deposit asked for).
        let mut doc = k.get_tx(ctx, &mut tx, "Booking", doc_id(&doc)?, false).await?;
        // Paid at once from what the client holds; a refusal refuses the booking (nothing of it is kept).
        if let Some((what, payer)) = &paying {
            let deposits = ctx.schema.packages.iter().any(|p| p == crate::payments::PACKAGE);
            if deposits && crate::payments::deposit_terms(&mut tx, ctx.tenant, &doc).await?.is_some() {
                return Err(Error::invalid("this service takes a deposit: pay it on the booking's page"));
            }
            pay_in(k, payer, &mut tx, &doc, what).await?;
            doc = k.get_tx(ctx, &mut tx, "Booking", doc_id(&doc)?, false).await?;
        }
        let token = token::mint(&mut tx, ctx.tenant, doc_id(&doc)?).await?;
        let root = settings::site_root(&mut tx, ctx.tenant).await?;
        let view = guest_view(k, ctx, &mut tx, &doc, &st, &root, &token, signed_in).await?;
        tx.commit().await?;
        let later: Vec<Value> = series.as_ref().and_then(|s| s["booked"].as_array().cloned()).unwrap_or_default();
        Ok(json!({"booking": view, "token": token, "later": later}))
    })
    .await?;
    Ok((201, view))
}

/// The booking behind a guest token, or 404 (unknown, expired and closed pages look the same).
async fn by_token(k: &Kernel, ctx: &Ctx, tx: &mut Tx, tok: &str, lock: bool) -> Result<(Settings, Doc)> {
    let st = open_page(tx, ctx.tenant).await?;
    let bid = token::resolve(tx, ctx.tenant, tok).await?.ok_or_else(|| Error::NotFound("booking".into()))?;
    let b = k.get_tx(ctx, tx, "Booking", bid, lock).await?;
    Ok((st, b))
}

/// What a guest sees of their booking. `signed_in`: the request is a signed-in client's, who may pay with a package.
async fn guest_view(k: &Kernel, ctx: &Ctx, tx: &mut Tx, b: &Doc, st: &Settings, root: &str, tok: &str, signed_in: bool) -> Result<Value> {
    let tz = notify::guest_zone(b, ctx);
    let now = Utc::now();
    let status = s(b, "status").unwrap_or_default();
    let start = time(b, "start_time").ok_or_else(|| Error::internal("booking without a start"))?;
    let end = time(b, "end_time").ok_or_else(|| Error::internal("booking without an end"))?;
    let active = ACTIVE.contains(&status);
    let position: Option<i64> = if status == "Waitlisted" {
        Some(
            sqlx::query_scalar::<_, i64>(
                "select count(*) + 1 from e_booking w join e_booking me on me.tenant_id = w.tenant_id and me.id = $2 \
                 where w.tenant_id = $1 and w.session_key = me.session_key and w.status = 'Waitlisted' and (w.created_at, w.id) < (me.created_at, me.id)",
            )
            .bind(ctx.tenant)
            .bind(doc_id(b)?)
            .fetch_one(&mut **tx)
            .await?,
        )
    } else {
        None
    };
    let st = match id(b, "service") {
        Some(sid) => match calendar::service(tx, ctx.tenant, sid).await? {
            Some(svc) => st.for_service(&svc),
            None => st.clone(),
        },
        None => st.clone(),
    };
    let (cancel_until, move_until) = (start - st.cancel_window, start - st.reschedule_window);
    let gift_cards: bool = sqlx::query_scalar("select gift_card_kind is not null from e_booking_settings where tenant_id = $1 limit 1")
        .bind(ctx.tenant)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or(false);
    let place = match id(b, "booking_location") {
        Some(l) => {
            sqlx::query_as::<_, (Uuid, String, Option<String>)>("select id, location_name, address from e_booking_location where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(l)
                .fetch_optional(&mut **tx)
                .await?
                .map(|(id, name, address)| json!({"id": id, "name": name, "address": address}))
        }
        None => None,
    };
    Ok(json!({
        "number": b.get("number"),
        "status": status,
        "service": {"id": b.get("service"), "name": b.get("service_name")},
        "staff": {"id": b.get("staff"), "name": b.get("staff_name")},
        "start_time": ts(start),
        "end_time": ts(end),
        "time_zone": tz.name(),
        "when": when(start, tz),
        "until": end.with_timezone(&tz).format("%H:%M").to_string(),
        "seats": int(b, "seats"),
        "location_type": b.get("location_type"),
        "place": place,
        "location": if matches!(status, "Cancelled" | "Expired") { Value::Null } else { b.get("location").cloned().unwrap_or(Value::Null) },
        "guest": {"name": b.get("guest_name"), "email": b.get("guest_email"), "phone": b.get("guest_phone")},
        "answers": rows(b, "answers").iter().map(|r| json!({"question": r.get("question"), "answer": r.get("answer")})).collect::<Vec<_>>(),
        "amount": money(d(b, "amount")),
        // Paid from the client's package (S3-9), how many of its units, and what the page offers to pay with.
        "paid_from": id(b, "paid_from").is_some(),
        "paid_units": b.get("paid_units").cloned().unwrap_or(Value::Null),
        "gift_cards": gift_cards,
        "signed_in": signed_in,
        "cancellation_reason": b.get("cancellation_reason"),
        "waitlist_position": position,
        "can_cancel": status == "Waitlisted" || (active && now <= cancel_until),
        "cancel_until": active.then(|| ts(cancel_until)),
        "can_reschedule": active && now <= move_until,
        // The staff member's outside calendar became busy then, and nobody has kept it (FEO-032).
        "clash": active && b.get("outside_clash").and_then(Value::as_bool).unwrap_or(false),
        "reschedule_until": active.then(|| ts(move_until)),
        "links": {"manage": st.manage_link(root, tok), "ics": st.absolute(&format!("{root}/manage/{tok}/booking.ics"))},
        // With Booking Deposits: the deposit asked for, and where to pay it while it is due.
        "deposit": if ctx.schema.packages.iter().any(|p| p == crate::payments::PACKAGE) { crate::payments::guest_view(k, ctx, tx, b).await? } else { Value::Null },
    }))
}

/// `GET /manage/{token}`.
async fn manage(k: &Kernel, ctx: &Ctx, user: Option<&Ctx>, tok: &str) -> Result<Value> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let (st, b) = by_token(k, ctx, &mut tx, tok, false).await?;
    let root = settings::site_root(&mut tx, ctx.tenant).await?;
    let view = guest_view(k, ctx, &mut tx, &b, &st, &root, tok, customer_of(user).is_some()).await?;
    tx.commit().await?;
    Ok(json!({"booking": view}))
}

/// `GET /manage/{token}/slots?from=&to=&time_zone=&staff=`: times to move to (the booking's own
/// time does not block them).
async fn manage_slots(k: &Kernel, ctx: &Ctx, req: &SiteRequest, tok: &str) -> Result<Value> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let (st, b) = by_token(k, ctx, &mut tx, tok, false).await?;
    let mut q = slots::parse(|key| query(req, key).map(str::to_string), notify::guest_zone(&b, ctx))?;
    q.seats = int(&b, "seats").max(1);
    q.place = id(&b, "booking_location");
    let sid = id(&b, "service").ok_or_else(|| Error::NotFound("booking".into()))?;
    let svc = calendar::service(&mut tx, ctx.tenant, sid).await?.ok_or_else(|| Error::NotFound("booking".into()))?;
    let st = st.for_service(&svc);
    let out = slots::find(&mut tx, ctx.tenant, &svc, &st, &q, st.public_rules(Utc::now()), Some(doc_id(&b)?), false).await?;
    tx.commit().await?;
    Ok(out)
}

enum Change {
    Cancel(Option<String>),
    Move(booking::Move),
}

/// `POST /manage/{token}/cancel {reason?}` and `/reschedule {start_time, staff?, seats?}`.
async fn change(k: &Kernel, ctx: &Ctx, user: Option<&Ctx>, tok: &str, what: Change) -> Result<Value> {
    with_retry(|| async {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let (st, b) = by_token(k, ctx, &mut tx, tok, true).await?;
        let after = match &what {
            Change::Cancel(reason) => booking::cancel(k, ctx, &mut tx, &b, reason.as_deref(), true, false).await?,
            Change::Move(m) => booking::reschedule(k, ctx, &mut tx, &b, m, true).await?,
        };
        let root = settings::site_root(&mut tx, ctx.tenant).await?;
        let view = guest_view(k, ctx, &mut tx, &after, &st, &root, tok, customer_of(user).is_some()).await?;
        tx.commit().await?;
        Ok(json!({"booking": view}))
    })
    .await
}

fn calendar_response(body: String, filename: Option<&str>) -> SiteResponse {
    let mut r = SiteResponse::text(200, "text/calendar; charset=utf-8", body);
    if let Some(f) = filename {
        r.headers.push(("content-disposition".into(), format!("attachment; filename=\"{f}\"")));
    }
    r.headers.push(("cache-control".into(), "private, max-age=300".into()));
    r.headers.push(("x-content-type-options".into(), "nosniff".into()));
    r
}

/// `GET /manage/{token}/booking.ics`: the booking for the guest's calendar.
async fn download(k: &Kernel, ctx: &Ctx, tok: &str) -> Result<SiteResponse> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let (_, b) = by_token(k, ctx, &mut tx, tok, false).await?;
    tx.commit().await?;
    let status = match s(&b, "status") {
        Some("Cancelled" | "Expired") => "CANCELLED",
        Some("Confirmed" | "Completed") => "CONFIRMED",
        _ => "TENTATIVE",
    };
    let summary = format!("{} with {}", s(&b, "service_name").unwrap_or("Booking"), s(&b, "staff_name").unwrap_or("us"));
    let event = booking_event(&b, summary, status).ok_or_else(|| Error::NotFound("booking".into()))?;
    let name: String = s(&b, "number").unwrap_or("booking").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    Ok(calendar_response(ics::calendar(Some("PUBLISH"), None, &[event]), Some(&format!("{name}.ics"))))
}

type FeedRow = (
    Uuid,
    Option<String>,
    Option<String>,
    crate::Instant,
    crate::Instant,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// `GET /feeds/{staff}.ics?v=&exp=&sig=`: a staff member's bookings (30 days back, a year ahead),
/// class sessions as one event each. Works whether or not the public page is open.
async fn feed(k: &Kernel, ctx: &Ctx, req: &SiteRequest, file: &str) -> Result<SiteResponse> {
    let not_found = || Error::NotFound("calendar".into());
    let staff: Uuid = file.strip_suffix(".ics").and_then(|v| v.parse().ok()).ok_or_else(not_found)?;
    let version: i64 = query(req, "v").and_then(|v| v.parse().ok()).ok_or_else(not_found)?;
    let expires: i64 = query(req, "exp").and_then(|v| v.parse().ok()).ok_or_else(not_found)?;
    let sig = query(req, "sig").ok_or_else(not_found)?;
    if expires < Utc::now().timestamp() {
        return Err(not_found());
    }
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let key = settings::existing_key(k, &mut tx, ctx.tenant).await?.ok_or_else(not_found)?;
    if !token::feed_signature_valid(&key, ctx.tenant, staff, version, expires, sig) {
        return Err(not_found());
    }
    let member = calendar::staff(&mut tx, ctx.tenant, &[staff]).await?.into_iter().next().filter(|m| m.feed_version == version).ok_or_else(not_found)?;
    let rows: Vec<FeedRow> = sqlx::query_as(
        "select id, number, service_name, start_time, end_time, session_key, seats, guest_name, guest_phone, status, location, notice_version from e_booking \
         where tenant_id = $1 and staff = $2 and status in ('Pending', 'Confirmed', 'Completed', 'No Show') \
         and end_time > now() - interval '30 days' and start_time < now() + interval '366 days' order by start_time, id limit 3000",
    )
    .bind(ctx.tenant)
    .bind(staff)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    // One event per session: a class with five guests is one hour in the teacher's calendar.
    let mut sessions: Vec<(String, Vec<FeedRow>)> = Vec::new();
    for r in rows {
        match sessions.iter_mut().find(|(k, _)| *k == r.5) {
            Some((_, list)) => list.push(r),
            None => sessions.push((r.5.clone(), vec![r])),
        }
    }
    let events: Vec<ics::Event> = sessions
        .into_iter()
        .map(|(key, list)| {
            let first = &list[0];
            let service = first.2.clone().unwrap_or_else(|| "Booking".into());
            let class = key != first.0.to_string();
            let guests: Vec<String> = list
                .iter()
                .map(|r| {
                    let mut g = format!("{} ({})", r.7.clone().unwrap_or_else(|| "Guest".into()), r.1.clone().unwrap_or_default());
                    if r.6.unwrap_or(1) > 1 {
                        g.push_str(&format!(", {} seats", r.6.unwrap_or(1)));
                    }
                    if let Some(p) = &r.8 {
                        g.push_str(&format!(", {p}"));
                    }
                    g
                })
                .collect();
            let seats: i64 = list.iter().map(|r| r.6.unwrap_or(1)).sum();
            let summary =
                if class { format!("{service} ({seats} booked)") } else { format!("{service}: {}", first.7.clone().unwrap_or_else(|| "Guest".into())) };
            ics::Event {
                uid: if class { format!("{}@bookings.ferrum", key.replace('/', "-")) } else { format!("{}@bookings.ferrum", first.0) },
                sequence: list.iter().map(|r| r.11.unwrap_or(0)).max().unwrap_or(0),
                stamp: Utc::now(),
                start: first.3,
                end: list.iter().map(|r| r.4).max().unwrap_or(first.4),
                summary,
                description: Some(guests.join("\n")),
                location: first.10.clone(),
                status: if list.iter().all(|r| r.9.as_deref() == Some("Pending")) { "TENTATIVE" } else { "CONFIRMED" },
                organizer: None,
                attendees: vec![],
            }
        })
        .collect();
    Ok(calendar_response(ics::calendar(None, Some(&format!("{} — bookings", member.name)), &events), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::Question;

    fn svc(questions: Vec<Question>) -> ServiceInfo {
        ServiceInfo {
            id: Uuid::now_v7(),
            name: "Massage".into(),
            active: true,
            description: None,
            duration: 60,
            before: 0,
            after: 0,
            interval: None,
            capacity: 1,
            price: Default::default(),
            item: None,
            location_type: "In Person".into(),
            location: None,
            staff: vec![],
            locations: vec![],
            rank: Default::default(),
            resources: vec![],
            questions,
            guest_repeats: 0,
            rules: Default::default(),
            sessions_only: false,
        }
    }

    #[test]
    fn guests_repeat_only_a_free_service_that_lets_them() {
        let with = |price: i64, most: i64| ServiceInfo { price: price.into(), guest_repeats: most, ..svc(vec![]) };
        assert_eq!(guest_repeats(&with(0, 4)), 4);
        assert_eq!(guest_repeats(&with(0, 1)), 0, "once is not a series");
        assert_eq!(guest_repeats(&with(25, 4)), 0, "a paid service is booked one at a time");
        assert_eq!(guest_repeats(&with(0, 400)), 52, "a year of weeks at most");
    }

    fn question(q: &str, kind: &str, options: &[&str], required: bool) -> Question {
        Question { question: q.into(), answer_type: kind.into(), options: options.iter().map(|o| o.to_string()).collect(), required }
    }

    #[test]
    fn intake_answers_are_checked() {
        let s = svc(vec![
            question("Any allergies?", "Yes/No", &[], true),
            question("Pressure", "Choice", &["Soft", "Medium", "Firm"], false),
            question("Age", "Number", &[], false),
            question("Notes", "Long Text", &[], false),
        ]);
        let rows = answers(&s, Some(&json!({"any allergies?": true, "Pressure": "firm", "Age": "42.0"}))).unwrap();
        assert_eq!(
            rows,
            vec![
                json!({"question": "Any allergies?", "answer": "Yes"}),
                json!({"question": "Pressure", "answer": "Firm"}),
                json!({"question": "Age", "answer": "42"})
            ]
        );
        let rows = answers(&s, Some(&json!([{"question": "Any allergies?", "answer": "no"}, {"question": "Notes", "answer": "Left\nshoulder"}]))).unwrap();
        assert_eq!(rows[1], json!({"question": "Notes", "answer": "Left\nshoulder"}));
        let errors = |v: Value| match answers(&s, Some(&v)) {
            Err(Error::Validation(e)) => e.into_iter().map(|e| e.message).collect::<Vec<_>>(),
            other => panic!("expected validation errors, got {other:?}"),
        };
        assert_eq!(errors(json!({})), ["Any allergies?: an answer is required"]);
        assert_eq!(
            errors(json!({"Any allergies?": "maybe", "Pressure": "Hard", "Age": "old", "Shoe size": "9"})),
            ["Shoe size: not a question of this service", "Any allergies?: answer Yes or No", "Pressure: choose one of the options", "Age: must be a number"]
        );
        assert!(answers(&s, Some(&json!("yes"))).is_err());
        assert!(answers(&svc(vec![]), None).unwrap().is_empty());
    }
}
