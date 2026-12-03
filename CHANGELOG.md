# Changelog

## 0.18.0

Needs Comms 0.15.0 (package `comms`: meetings of another app's record, calendars for another app), Forms (package
`forms` 0.2.3), ERP with stored value paid by a customer's own account (accounting 0.4.4, selling 0.2.5) and, for
memberships, Finance 0.14.0 (package `finance` 0.3.0), and a platform that takes `agent.money: true` on an action
(N12). Package `bookings` 0.2.0: Booking gains `paid_from`, `paid_units`, `paid_entry`, `paid_back` and the actions
Packages That Can Pay It, Pay From a Package and Pay With a Gift Card; Booking Settings gains Gift Cards; Booking
Staff loses its outside calendar address. Three connectors ship with the app: Bookings with Mail and Calendar
(`bookings_comms` 0.1.0), Bookings and Forms (`bookings_forms` 0.1.0), Booking Memberships (`bookings_memberships`
0.1.0). Bookings no longer compiles against Comms. Interface: the guest's booking page (`ui/dist` rebuilt in the build
phase).

- **Video meetings and guest mail through Comms' operations.** A video booking's meeting is opened in the booking's own
  transaction once its status is final (a booking waiting for its deposit has none), moved with it, and ended when it is
  cancelled, the room closed by Comms after the commit; a guest's mail is a Comms mail with its calendar invitation,
  one per notice.
- **Bookings in the staff member's calendar.** A confirmed booking is an event in its staff member's calendar in the
  Mail, Chat and Calendar app, moved and cancelled with it; what makes them busy there (their own events, a
  subscription, a calendar kept in step with Google or Microsoft) hides slots and marks clashes, read every quarter of
  an hour and at once when it changes. The outside calendar address on a staff record is gone.
- **Every guest notice by text.** Requested, confirmed, waitlisted, moved, cancelled, deposit due, released and
  refunded go by text too when the guest gave a number, once per notice.
- **A feedback survey after a visit.** With Forms, a guest whose booking is completed is asked once by the survey
  Booking Settings (or the service) name, and the score is kept on the booking.
- **Packages, gift cards and memberships.** A client pays a booking from the package or account they hold in ERP
  (signed in, when booking or afterwards on the booking's page), and anyone pays with a gift card, in part when it
  holds less; a package's unit goes back when the booking is cancelled in time, or by the business, once. With
  Finance, a service may be for members only, and members may pay a member price.
- **Cancelling is classed as money for agents.** Cancel Booking and Cancel This and Later move a deposit or a package,
  so an agent always needs a person for them; We Cancel It and Cancel Session stay a person's decision.

## 0.17.0

Needs a platform with AG-4 (agents' calls classified) and ERP's `selling.company.customer_for` (Selling 0.2). The
package `bookings` is 0.1.1: Booking Settings gains `brand` (a link to Brand) and the action Allow Embedding; a new
portal role, Booking Guest. Interface: the guest pages.

- **Customers see their own bookings.** Every customer of the portal holds Booking Guest without being given it: the
  bookings made with their own proven address, to read (without the staff's side of them: staff, rooms, notes,
  invoices) and to cancel. A customer's cancellation keeps to the guest window, as the guest's link does; staff
  cancel at any time.
- **The workspace's brand on the booking page, and on other sites.** The page wears the brand Booking Settings name
  (else the one its address gives) in the kit's public frame: logo, colours, typeface, footer and links. Allow
  Embedding (Booking Settings) names the sites that may show the page in a frame, at most ten.
- **Reminders by text.** A guest who gave a phone number gets each reminder by text as well as by email, through the
  workspace's text channel (the Telecom app's simulator, or a provider the workspace connected), once per reminder.
- **ERP finds a staff booking's customer through its operation.** `selling.company.customer_for` is declared in
  `uses` and asked through the gate; ERP's crate is no longer a dependency of the app. In a workspace with no company
  at all, a staff booking's guest gets a customer of their own, as a public booking's always does.
- **What an agent's call is.** Every entity and visible action declares its agent block (AG-4): confirming,
  keeping a clash, cancelling a class session or a booking as the business, and Allow Embedding are a person's
  decisions; cancellations and resetting feed links are destructive; Bookings' own tables hold no money.

## 0.16.4

Needs the same platform as 0.16.3. No database change.

- **Every visible action has a contract.** Confirm, Cancel Booking, Keep Despite the Clash, Mark Completed, Mark No
  Show, Create Sales Invoice, Guest Self-Service Link, Repeat and Cancel This and Later on Booking, and Calendar Feed
  Link and Reset Calendar Feed Link on Booking Staff, now say their effect, what they return and what "done" means,
  and declare the parameters their handlers read, so an agent or an outside caller uses them through the gate as a
  person does. The two feed actions are transactional (the workspace's signing key is made on first use).
- **The two cancellations, said where they are described.** Cancel Booking is a cancellation on the guest's side
  (the service's terms decide the deposit, also when staff press it for a guest who phoned); We Cancel It is the
  business's and returns the deposit in full.

## 0.16.3

Needs the same platform as 0.16.2. No database change. Interface only.

- **Locations on the booking page.** With more than one active location the page asks "Where would you like to come?"
  first (`?loc=` in the address); then it offers only the services offered there, with the people who work there or
  everywhere, and that location's free times, starting in its time zone until the guest chooses one. A location with
  nothing offered says so, with a way back to the others; a location in a stale link falls back to the list. The
  guest's booking page names the location. With one location, or none, nothing changes.
- **Locations on the schedule.** A Location filter (with more than one location) shows that location's people and
  those who work everywhere. A new booking or class session asks for the location only when there is a choice and the
  person chosen works everywhere; it starts from the filter.

## 0.16.2

Needs the same platform as 0.16.1. No database change.

- **A guest is never matched to an existing customer.** A booking made on the public page gets a customer of its own,
  made from the name, email and phone typed there; its invoice and deposit are that customer's. Before, a guest who
  typed an existing customer's email or phone was put on that customer: the booking and its deposit invoice landed on
  their account (and in their portal). A booking staff make still finds the customer by email or phone digits, and a
  booking for a chosen customer keeps them.
- **Class sessions' database guards hold no writes while they are added.** The session's check constraint is added
  `not valid` and validated in a statement of its own; its unique key and its index by teacher and time are the
  entity's own (`unique`, `indexes`), which the schema sync builds without holding writes (they were
  `bookings_session_key` and `bookings_sessions_ahead` in `sql/002_sessions.sql`). The overlap constraint stays in
  the file: PostgreSQL cannot add it `not valid`, and the table is new and empty when it runs. Each statement may run
  again.

## 0.16.1

Needs Ferrum with K0-1 (`reports::readable_choice`, `readable_default`, `readable_columns`). No database change.

- **Reports follow what the reader may read.** A report grouped by a field the person cannot read is refused; with no
  grouping asked for, a hidden default falls back to the first grouping they read; a column of a field they cannot read
  is left out, with its values in every row and in the totals. Before, a role that hid a booking's source, service or
  amount still saw them through the reports.

## 0.16.0

Needs the same platform as 0.15.1. Database: two new entities (Booking Location, Service Location) and five fields
(`BookingStaff.location`, `BookingResource.location`, `BookingService.locations`, `Booking.booking_location`,
`BookingSession.booking_location`); no SQL file. Interface rebuilt (names only).

- **Locations with their own staff, rooms, services and opening days.** A staff member and a room belong to one
  location or to every location; a service lists where it is offered. Every booking and class session is at one
  location, chosen as asked, else the named staff member's, else the only one the service is offered at; only that
  location's staff and rooms are candidates, and its opening calendar replaces the business calendar there. Moving,
  promoting and restoring keep the location; an edit cannot change it.
- The public routes take `location` (`/slots`, `/book`) and answer the active locations (`/services`) and a
  booking's place (`place` in the guest's view). `find_slots` takes `location` too, declares its parameters and is
  a `query` operation with a contract.
- The closed-calendar check of upkeep reads each location's opening calendar.
- A workspace with no location works exactly as before.

## 0.15.1

Needs the same platform as 0.15.0. No database change. Interface only.

- **Class sessions on the schedule.** The schedule draws every scheduled session, booked or not ("0 of 12 seats"),
  with the session's own seats. A "New class session" button (for a person who may schedule, where a class exists)
  schedules one. The session's sheet lists who has a seat, says "Nobody has booked yet." when empty, and offers Move,
  Repeat and Cancel session to a person who may change sessions; each dialog shows the server's refusal beside its
  field and keeps what was typed.

## 0.15.0

Needs the same platform as 0.14.0. Database: one field, `Booking.cancelled_by`. Three operations on Class Session.
Interface rebuilt (names only).

- **Cancel Session** (`cancel_session {reason?}`): the session and every seat and waitlist place in it are cancelled
  in one transaction, waitlist places first so no freed seat is offered to them; each guest is told once.
- **Move** (`move {start_time, staff?, resource?}`): the session and every seat go to a new time, teacher or room,
  decided once for the whole session; a time that is taken refuses and nothing changes. Waitlist places move
  silently. Moving it where it is changes nothing.
- **Repeat** (`repeat {every, count, skip_conflicts?}`): a timetable of later sessions at the same local time, whole
  or nothing unless taken dates are skipped.
- **A business cancellation returns the whole deposit.** Until now a cancellation made by staff was settled by the
  service's terms like a guest's: inside the refund window the deposit was kept. A new Booking action, We Cancel It
  (`cancel_by_business`), marks the booking `cancelled_by: Business` and a paid deposit comes back in full whatever
  the terms. Cancelling a class session always does so for every seat. Cancel Booking stays the guest's cancellation
  (`cancelled_by: Guest`), settled by the terms, as before.

## 0.14.0

Needs the same platform as 0.13.0. Database: a new entity, Class Session (`e_booking_session`), and
`sql/002_sessions.sql` (its overlap and key constraints); one field on Booking Service, `sessions_only`. Interface
rebuilt.

- **Class sessions scheduled ahead.** A manager schedules a dated session of a class (service, teacher, start, its own
  seats, its room) before anyone books it. From then on it holds its teacher's time and its room: no appointment or
  other session can take them, and two sessions of one teacher cannot overlap (the database refuses it too). Its
  seats share its own key, `s/{id}`. Guests are offered it like any time, even off the grid.
- **Only Scheduled Sessions**, a switch on a class: offered only at its scheduled sessions. Off (the default) the class
  keeps opening a session at any free time, as before.
- A session's seats can be changed but never below the seats taken; its time, teacher and room do not change by an
  edit; it is deleted only while nothing is booked in it. Bookings Managers schedule; Bookings Users read.
- Not built yet: cancelling, moving and repeating a session as one thing, and unbooked sessions on the schedule.

## 0.13.0

Needs the same platform as 0.12.0. Database: two fields on Service Staff (`priority`, `weight`). Interface rebuilt.

- **Priorities and weights.** Each row of a service's staff list has a priority (0 to 100) and a weight (1 to 100).
  When a guest leaves the choice of person to the business, the highest priority free at that time is booked; among
  equal priorities the day's bookings are shared in proportion to weight, then by booked minutes, then the heavier
  weight. Rows saved before this release read as priority 0 and weight 1, which is the order of 0.12.0.
- Not built: collective bookings with several hosts.

## 0.12.0

Needs the same platform as 0.11.0. Database: one field, `BookingSettings.remind_staff`. Interface rebuilt.

- **Staff are reminded too.** A new setting, Remind Staff Too (Booking Settings, Guest Self-Service), off until a manager
  switches it on. When on, the booked staff member gets an in-app notice at each reminder time: once for an appointment,
  once for a whole class session, at the same offsets as the guest's and also when they made the booking themselves. A
  moved booking is reminded again at its new time. A new message template, `bookings.staff_reminder`.
- Not changed: when several offsets are due in one round only the nearest goes (the others are recorded as skipped).

## 0.11.0

Needs the same platform as 0.10.1. Database: one field, `Booking.guest_language`. Interface rebuilt.

- **Every message is a template.** The sixteen messages Bookings sends (nine to guests, seven to staff in the app) are
  message templates of the platform, listed under Settings, Message templates: an administrator edits, resets and
  translates them. Each default says what the code said; the wording is no longer built in Rust.
- **A guest waiting for a deposit is told to pay.** The "request received" mail of a booking that waits for its deposit
  becomes "Deposit due": how much, until when the time is held, and the guest's own booking page as the link to pay. The
  "released" mail no longer says a deposit paid now confirms the booking when it can no longer be paid, and gives the link
  only while it can.
- **Without the Mail app guests are emailed through the server's own mailer** in the same words (the attached calendar
  invitation still needs the Mail app).
- **The guest's language is kept.** The booking page sends the language it is shown in; it is stored as
  `Booking.guest_language` (read-only, erased with the guest) and the guest's messages come in it when the template has
  it. A badly written tag is dropped, never a refusal.

## 0.10.1

Needs the same platform as 0.10.0. No database change. Interface, and one field added to the guest view.

- **A guest can reach the payment step of a deposit.** The guest's own booking page says how much is due, until when the
  time is held and has a button to the payment page; it asks the server again until the payment page exists (the gateway
  writes its address a moment after booking) and until the payment has arrived. A booking that waits for a deposit no
  longer says "Waiting for confirmation" and that the business will confirm it by email, and one whose time was released
  but whose request is still payable still offers the payment. A deposit paid and a payment that did not go through are
  shown. The page links only to an `https://` address.
- **`deposit.pay_by`** is added to the guest view (`GET /manage/{token}`, `POST /book` and the cancel and reschedule
  answers): while the request is `Initiated`, until when the booking is held (the earlier of the request's expiry and the
  hold) or, once released, until when the request lasts.

## 0.10.0

Needs Ferrum 0.4.0 (apps' upkeep runs one workspace at a time, on whichever replica is free).

- **Upkeep is one workspace's.** `maintenance(k, tenant)` and `maintenance_at(k, tenant, now)` send change notices and due reminders, close waitlists, fill freed seats, purge expired guest links and read staff members' outside calendars for the workspace the platform hands them; the list of workspaces and the installation check are the platform's.

No database or interface change.

## 0.9.1

Needs the same platform as 0.9.0. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `06bd1a2`.

- The two routes to the screens apps no longer have (`apps/:app/settings`, `x/:app/:page`) are gone.
- The page starts through the frontend's `mountApp`; the interface lint has no baseline file any more. The pages guests open
  stay outside the sign-in, as before.

## 0.9.0

Booking Deposits (package `bookings_payments` 0.2.0, connector 0.3.0) needs Commerce 0.13 (`requires: {commerce: ">=0.13"}`)
and the platform that lets an app call another's operation (Ferrum main 44520a63). No database change, no interface change.

- **Deposits go through Commerce's operations, not its code.** Booking Deposits declares what it uses of Commerce
  (`uses` in its package, each at `^0.6`): `commerce.sales_invoice.request_payment`, `commerce.payment_request.refund`
  and `commerce.payment_request.cancel`. Bookings calls them through the platform's gate (`Kernel::call_tx`) with its own
  vault handle, in the booking's transaction as before, so a booking and its deposit request commit together or not at
  all. The install screen lists the three uses; disabling Booking Deposits withdraws them, and new bookings confirm
  without a deposit as before it was installed.
- **Once per booking and step.** Each call has a key of the booking and the step: `deposit:{booking}` (the request),
  `deposit-cancel:{booking}` (an unpaid request stopped), `deposit-refund:{booking}` (cancelled by the terms) and
  `deposit-late-refund:{booking}` (paid after its time was taken). The same step again is answered with what was done
  the first time, and makes no second request or refund.
- **Receipted as Bookings'.** Each call's receipt names Bookings and the person it acted for: nobody for a guest on the
  booking page or for upkeep, the clerk who cancelled.
- **What changed that a person may see.** A refund a clerk's cancellation asks for names the clerk as `requested_by`
  (it named the system), and the payment request is made on the clerk's or the page's behalf. A store payment method that
  does not exist refuses the booking on `gateway` (it was `payment_method`). A booking whose invoice is owed nothing
  still refuses with "nothing to ask for on the booking's invoice".
- `ferrum-app-commerce` is a development dependency only: the suite registers Commerce to answer the calls.

Tests: `deposits_end_to_end` keeps its outcomes and adds: one receipt per call, by Bookings, for the guest (no person)
or the manager, under the booking's keys; the same deposit request and refund asked again are answered `repeated` with
the same records and no new receipt; a payment method the store lacks refuses the booking with nothing kept (no booking,
invoice, request or receipt); with Booking Deposits disabled, a guest's booking is confirmed without a deposit and a call
as Bookings is `forbidden`, writing nothing. `video_meetings_end_to_end` gives Comms LiveKit's key and secret through
Comms' vault, as Comms 0.25 reads them.

## 0.8.0

- **A guest's customer is the one ERP finds or makes for a person** (`ferrum_app_erp::portal::customer_for`, ERP 0.28.3), which ERP took from Bookings' own. A customer a web shop made at a guest checkout under the guest's address is no longer theirs, since anyone may type anyone's address there: they get a customer of their own, found again next time. The lock that makes two bookings at once for one address find one customer is ERP's now, so a booking and another app's call for the address (Learn's purchases, for one) wait for each other. A booking without a guest name, or with neither an email nor a phone number, still gets no customer. ERP is a dependency of the app now, not of its tests only.
- **Closed and Extra Open Dates are gone from Booking Settings.** Dated closures and openings are the working calendars' exceptions (Admin, Calendars), which availability has read since 0.7.1. The old field (`calendar_dates`, rows of `BookingCalendarDate`), the upkeep that moved its rows into the calendars, and the two tables that remembered the move (`bookings_calendar_moved`, which nothing read since 0.7.2, and `bookings_calendar_rows_moved`) are removed. The package's SQL is one file, `sql/001_bookings.sql`, with the outside calendars' busy times folded in. A database that applied the old files refuses the changed one: create it again.

## 0.7.4

Bookings reads its secret fields (Booking Settings' key that signs calendar feed links, a person's outside calendar address) with its own handle on the vault, in the same transaction as before, instead of the platform's reader that any app could use, which is deprecated. It registers as itself (`hooks.app("bookings", …)`) to be given that handle; another app's test that registers Bookings does the same. Needs a platform with the vault's field reader (0.3.8 on the platform's main from cdec881). Feeds, guest links and outside calendars work as before; while the vault is closed they refuse plainly. No database or interface change.

## 0.7.3

- **A guest's links without a Server Address.** With Booking Settings' Server Address (`public_url`) empty, the links a guest is sent (the self-service page and its endpoints, the calendar invitation) and the ones `guest_link` hands out used to be relative, so they did not work from an email. They now come from the platform's address for people outside (`Kernel::person_link`): through the operator's link host when there is one (`FERRUM_LINK_HOST`), so a link sent today keeps working when the workspace's address changes, else the workspace's own address. The booking page goes through `/go/{workspace}/s`, since a page of the interface is served only by the workspace's main host (its portal's host sends everything but the portal, sign-in and the API to the portal); the endpoints (`/api/site/…`) through `/go/{workspace}/p`. A staff member's calendar feed, which calendar services fetch, starts where services call back (`FERRUM_HOOKS_HOST`, else the server's public address). With a Server Address (or a Manage Page URL) set, nothing changes; with no address at all, links stay relative. The booking page's address the settings page shows is still the setting's or the page's own. No database change, no interface change.

## 0.7.2

- **A closed day cannot stay bookable through the old field.** 0.7.1 moved Booking Settings' Closed and Extra Open Dates into the calendars once per workspace, so a date written there afterwards (by an administrator on the old screen, an import, an API client, or between a server upgrade and the workspace's app update) was never read. The upkeep now moves every row it has not moved yet, on every run (a row naming a calendar that does not exist yet waits and is tried again), never over an exception the calendar already has for that date. A moved row is remembered, so an exception an administrator removes later is not put back. The rows stay readable. A date written there takes effect within a minute, at the next upkeep, not at the moment of saving.

## 0.7.1

- **Dated exceptions of a platform calendar are honoured.** Availability, the **Outside Opening Hours** mark and the Staff Utilization report now take open time from the platform calendar's own functions, so its hours, weekends, holidays and dated exceptions are one source: a Saturday opened by an exception is offered, a Wednesday closed from 09:00 is not, a closed afternoon or an opened holiday works, also on a day the clocks change. A missing or unusable calendar still counts as closed, and staff without a calendar keep their weekly hours.
- **Closed and Extra Open Dates in Booking Settings are superseded.** The first upkeep after the upgrade moves each row into the exceptions of the calendar it names (the business calendar when it names none; when the workspace had none, a calendar `bookings_business`, open all day in the workspace's zone, is made and named), never over an exception the calendar already has for that date, one per date (the first row wins). The rows stay readable; rows entered afterwards are not read. One difference: an extra opening on a weekday now replaces that day's hours instead of adding to them.

## 0.7.0

- **A video meeting for each booking** (BK-48). A Video service that states no link of its own gives each booking its own meeting in the Mail, Chat and Calendar app (needs Comms 0.15.0 and a meeting server) once the booking is confirmed, hosted by the booked staff member. The guest's own join link, which needs no account and admits only to that meeting, becomes the booking's Where: the booking page, the confirmation, the reminders and the calendar entry all carry it. Rescheduling a booking moves its meeting (the link stays the same); cancelling or expiring it ends the meeting and the link stops working. Without Comms, without a meeting server, without the workspace's public address in Comms settings, or when the service states its own link, bookings are exactly as before; a meeting that cannot be made never stops a booking. A class's guests each get their own meeting for now.
## 0.6.2

The interface knows what 0.6.0 added. A booking whose time a working calendar closed shows a warning mark, **Outside opening hours**, with what to do (move it, or confirm with the guest): on the schedule's block, on Today, on a pending booking waiting for an answer and at the top of its sheet. **Expired** is muted like Cancelled, holds no block on the schedule, and a guest opening it is told it expired and why. The new fields' and options' names (working calendars, per-service rules, the unpaid-deposit hold, Expired, Restored, Refunded) are in Arabic and Hindi too. Rebuilt with Ferrum-Frontend 76c4fad.

## 0.6.1

Rebuilt with Ferrum-Frontend 9e7190c, the design system as tuned after the landed build was reviewed. The left menu's icons are chosen so that none repeats on more than three rows and each fits its row; their drawings load beside the first page instead of inside it, so the page starts lighter; a row that scrolls sideways fades at the edge where there is more, in every browser and with reduced motion; a printed record leaves out empty fields and keeps its totals with the table; menus and popovers sit inside the page's landmarks for assistive technology; a selection bar folds what does not fit into More on a narrow screen. Nothing else changes.

## 0.6.0

- **Working calendars.** A staff member, a resource and Booking Settings may name a working calendar from Admin, Calendars. A staff member is then bookable in that calendar's open time (inside the business calendar's, when one is set), so a holiday entered once closes every service; a resource only in its calendar's. Booking Settings keeps **Closed and Extra Open Dates** per calendar (empty: the whole business), for a one-off closure or an extra open Saturday. Staff without a calendar keep their weekly hours as before. A booking whose time a calendar later closed stays and is marked **Outside Opening Hours**.
- **Rules per service.** A service may set its own minimum notice, how far ahead, cancellation and reschedule windows, manual confirmation and reminders; empty ones follow Booking Settings.
- **Unpaid deposits** (Booking Deposits 0.2.0). A booking waiting for its deposit holds its time for **Unpaid Deposit Holds Its Time** minutes (on the service or the settings), or else until its deposit request expires. Then it is **Expired**, its time released and the guest told. Paid late, it is restored when its time is still free, and refunded in full when it was taken.
- **Guests are customers at once.** A booking links the guest's ERP Customer, found by email (or phone digits) or made, when it is booked rather than when it is invoiced.

## 0.5.1

The interface follows the upgraded design system, rebuilt with Ferrum-Frontend 76c4fad. Text uses the kit's type roles (nothing under 12px) and controls its height tokens; loading shows skeletons shaped like what is coming; empty, no matches, denied, offline and failed are told apart; status colours come from stored state ids. The interface check now runs the UI lint against an empty baseline. The schedule's hour labels no longer wrap.

## 0.5.0

A booking whose staff member's outside calendar becomes busy at its time after it was booked is marked **Clashes With the Staff Calendar** (FEO-032):
- The staff member is told in-app.
- The guest's page says their host is no longer free then, and offers another time where the booking can still be moved.
- Moved to a free time, the mark goes; the calendar free again, it goes too.
- Keep Despite the Clash leaves the booking at its time, and it is not marked again there; moved, it is checked again.

What stays as it was:
- A guest repeats a booking from the page only for a free service.
- A series a person repeats is the business's bookings at the guest's request: invoiced, without a deposit per date.
- A no-show keeps its deposit, and only a cancellation settles one.

Rebuilt with Ferrum-Frontend 69de8aa, with the new fields and words in Arabic and Hindi.

## 0.4.18

The reports it defines in code (their titles and parameters) have names in Arabic and Hindi too, with its models' and manifest's (250 each in ui/src/locales/names). Translated by the model, to be reviewed by native speakers.

## 0.4.17

Rebuilt with Ferrum-Frontend 43d7779: the names of its models, fields and manifest in Arabic and Hindi (249 each in ui/src/locales/names, which the platform serves to every page of the workspace, so a record's labels, the launcher and the bar read in the person's language), and the sentences its pages still showed in English (split around a link or a figure, built in code from a template or word by word) whole and translated (370 words each in ui/src/locales). Translated by the model, to be reviewed by native speakers.

## 0.4.16

Rebuilt with Ferrum-Frontend 046a3a2: the sentences its pages built in code (counts, dates, what a toast or a screen reader says) go through t() too, as whole sentences where code chose a word, and carry built-in Arabic and Hindi (339 words each in ui/src/locales, translated by the model and to be reviewed by native speakers). The later dates of a guest's series are recorded as booked from the page, as the first is.

## 0.4.15

A guest books a series from the booking page: every week, 2 weeks, 4 weeks or month, as many times in all as the service lets them (BookingService.guest_repeat_max, 0 by default), each at the same local time. It is booked whole or not at all, and a date that is taken is named; the confirmation lists the later dates. Only free services repeat for guests: a paid one is booked one at a time, its deposit being the first booking's. The guest page's new words are in Arabic and Hindi.

## 0.4.14

The assistant knows what its records mean in its pages (contributes.shell.assistant): their states, what counts and where figures come from, with questions it suggests asking there.

## 0.4.13

Rebuilt with Ferrum-Frontend 389b2af: its own words carry built-in Arabic and Hindi (305 words each, ui/src/locales, translated by the model and to be reviewed by native speakers), fetched for the page's language only. The labels it keeps in objects, its dialogs, its page titles and the words it keeps in variables go through t() as well, and the names and sizes it shows as they are keep their order right to left. Its pages are drawn once their words are in, and its entry carries only the parts of the kit it uses.

## 0.4.12

Rebuilt with Ferrum-Frontend 1f5981d: an action's link, code or token shown once is kept in a dialog to copy, and on a page that reads right to left, English left untranslated keeps its own order. Its own words go through the kit's t() (272 places), so a workspace's own words for its language reach them, and Admin, Interface words lists them under it (dist/words.json).

## 0.4.11

Rebuilt with Ferrum-Frontend 8a1c2e7: a workspace's own words for its interface (Admin, Interface words) reach its pages as they load; an attachment field that holds a picture shows it; and a value another record already has is said so, where the form said the record had been changed by someone else. Its own screens' margins, paddings, borders, alignment and insets go by the line's start and end, so they mirror right to left as the kit's do; what it places by coordinates (boards, timelines, charts, handles) stays as it was.

## 0.4.10

Rebuilt with Ferrum-Frontend 9d80f4f: right to left, its pages mirror as they read (icons that point along the line, margins and alignment by the line's start and end, arrow keys along it), and the records pages' words are in Arabic and Hindi.

## 0.4.9

Rebuilt with Ferrum-Frontend 204b713: a new record's box whose default is 1 shows ticked, as it is saved.

## 0.4.8

Rebuilt with Ferrum-Frontend 6cfda39: an action's dialog says every refusal, the errors on what the action made (another record's rows) among them, and an action with parameters and a confirmation asks once.

## 0.4.7

Rebuilt with Ferrum-Frontend b39fffb: its pages show times on a person's own clock when they chose one on their Account page, while today and due dates stay on the workspace's day.

## 0.4.6

A booking's history is on the workspace's clock, as the team's board is; guests keep their own. Rebuilt with Ferrum-Frontend d350579, so its records' pages show times on the workspace's clock too, a draft numbered on submit is headed as a draft, and a record of an app that is not installed says so.

## 0.4.5

Rebuilt with Ferrum-Frontend 20d08e5: a record page reads an empty number or check as the server does, so an action whose condition needs one shows, and a workspace's settings open as their one record.

## 0.4.4

A booking's record page offers what it can do: Repeat asks how often, how many bookings in all and whether to skip times that are taken, and Cancel Booking and Cancel This and Later ask for the reason the guests see. They read those and never asked, so from a record page Repeat always failed and cancelling kept no reason. Reschedule and Find Free Slots need a time and show free times, which the schedule's booking sheet does: a record page no longer offers them as buttons.

## 0.4.3

Rebuilt with Ferrum-Frontend ae13c69: in a workflow state that names what may change, the other fields show read-only, and the fields the state needs show required.

## 0.4.2

Personal-data requests find booking records by the person's phone number as well as their email, and list the booking records holding their name apart, for an administrator to judge (never erased for the name alone) (Ferrum's FERRUM-PRIVACY-002).

## 0.4.1

Rebuilt with Ferrum-Frontend daeadda: after an action runs, a record page shows what the action said it did rather than only that it is done.

## 0.4.0

Outside calendars (FERRUM-BOOKINGS-004): what a staff member's own calendar elsewhere says now
keeps guests from those times, as a booking does.

- A staff record takes the address of a calendar of theirs in iCalendar format (Google Calendar's
  secret address in iCal format, Outlook's published ICS link, an iCloud or Nextcloud subscription
  link, Ferrum Comms' own feed). It is a secret: it opens their calendar, so it is never shown again
  or repeated in a message.
- Every quarter of an hour the upkeep reads it through the platform's vetted client (https, never
  a private address, 15 seconds, 5 MB) and keeps only when they are busy, never what an event is.
  A time it covers, with the service's buffers, is not offered ("busy in their own calendar").
- Events marked free (`TRANSP:TRANSPARENT`, Outlook's free) or cancelled are not busy. Recurring
  events are expanded with their exceptions, and a moved occurrence counts where it went, by the
  icalendar crate (rrule underneath) rather than by hand; all-day events and floating times are
  read in the staff member's zone, Outlook's Windows zone names are mapped, and a zone nobody knows
  is taken as the staff member's own.
- A reading that fails says why on the staff record (Outside Calendar Problem), and what was read
  before still counts; an address taken off the record takes its busy times with it.

Not yet: a booking already made is not flagged when an outside calendar later says the staff
member is busy then; nothing is written to the outside calendar beyond the feeds and invitations
Bookings already sends.

## 0.3.1

Rebuilt with Ferrum-Frontend 89b7cc7: a field's label names its control for assistive technology, and a record whose title is a link shows that record's title, not its id.

## 0.3.0, and Booking Deposits 0.1.0

Deposits and refunds (FERRUM-BOOKINGS-003), in a connector app with Commerce, Booking Deposits,
offered where both are installed.

- A service can take a deposit (a share of its price) when a guest books it, refunded whole when the
  booking is cancelled at least so many hours ahead, and kept in part (a share of it) later.
- A guest's booking of such a service waits as Pending: it is invoiced at once, and the deposit is
  asked for through the store's payment method named in Booking Settings. The guest's booking view
  shows it and where to pay it. Paying confirms the booking; the rest is paid on the day.
- Cancelling it settles the deposit by the terms: an unpaid one stops being asked for and its invoice
  is cancelled; a paid one is kept in part, the invoice credited for the rest, and what was paid
  beyond what is kept goes back through the gateway once a person approves the refund (Commerce 0.7.0).

Not yet: a deposit for a booking staff make (only guests' bookings ask for one), and asking for the
rest online before the day.

## 0.2.0

- A booking page guests can use. At `/bookings/book/{workspace}`, with no sign-in: choose a service,
  a person when more than one gives it, a day on a month calendar (days with times are marked, and
  the first is chosen for you) and a time, shown in the guest's own time zone with a 12 or 24 hour
  clock. Then their details and the service's questions, with the server's complaints beside the
  field they are about. A time taken while they typed disables Confirm with a message. A full class
  offers its waitlist. Phones get the same steps, with the button to book where a thumb is.
- A guest's own booking page, which the links in their emails now open: what was booked and where,
  add to a calendar (a file, Google, Outlook), choose another time from what is really free, or
  cancel with a reason, for as long as the business allows.
- The schedule, the team's home: a day by person (or by room) or a week by day, bookings sized to
  how long they last with their buffers shaded, working hours lit, time off hatched, a line at the
  current time, and a class as one block with its seats. Press an empty time to book it with the
  person and start filled in. Drag a booking to move it, or press M on it and use the arrow keys:
  it shows at once and goes back, with the server's reason, if refused. Bookings that wait for an
  answer sit in a strip above, to confirm or decline.
- A booking opens in a sheet: when, who, where, what they answered, what it costs and the history,
  with the buttons its status allows. Moving it shows real free times (its own time counts as free
  to it), cancelling asks for a reason and says whether the guest is told, and a booking can be
  repeated or invoiced from it.
- Today: what needs an answer, what is under way, what comes next, and what is over and still to be
  closed (did they come?), for the person's own bookings or everyone's.
- Booking page: open or close online booking, copy the address (or a service's own), and change the
  rules people change most: confirming by hand, notice, how far ahead, when guests can still cancel
  or move, and reminders.
- Guest links in emails and calendar files lead to that page, unless the business has set a page of
  its own. Asked with `waitlist=1`, the public slot list also names a full class, marked full, so a
  page can offer its waitlist (the list is as it was without it); Find Free Slots takes the booking
  being moved, so its own time is not offered as taken.

- Repeating bookings: the Repeat action makes a booking the first of a series, weekly, every 2 or 4
  weeks or monthly, at the same local time for the staff member across a change of the clocks. Each
  occurrence is an ordinary booking, placed and checked as any other. A series is booked whole, or
  names the date that is taken and books nothing, unless the caller asks to skip what does not
  fit. Cancel This and Later ends one from any point on.

## 0.1.1

- Requires the ERP app (Ferrum docs/plan/apps-ui.md §13): installing it in a workspace without ERP
  installs ERP whole, with its interface, rather than a few of its packages.
- Declares where it keeps people's personal data, so Administration → Personal data exports and
  erases it for a person (by email).
- Guests get their emails without the Mail app too: when it is not installed, notices and
  reminders go through the server's own mailer, with an add-to-calendar link.
- The public write throttle (30 booking changes per address in ten minutes) is counted in the
  database, so it holds however many replicas serve the booking page.

## 0.1.0

- First release. Appointment scheduling on Ferrum: services as one-to-one appointments or group
  classes (duration, buffers, price and invoicing item, seats, locations, intake questions), staff
  with their own time zones, split working hours and time off, and capacity-limited rooms or
  equipment. A pure availability engine (DST-correct, slot grid, notice and advance windows,
  buffers, seats, resources, fair "any staff" choice) decides both the slots offered and the
  bookings taken, under ordered row locks and a database exclusion constraint, so double bookings
  cannot happen even under concurrent requests. Full classes keep waitlists that fill themselves
  when seats free up. A public booking page API (services, slots in the guest's zone, booking with
  validation, honeypot and throttling, token-based self-service to view, reschedule and cancel
  within windows, `.ics` downloads) sits next to document actions for staff and AI agents
  (confirm, reschedule, cancel, complete, no-show, invoice once at the booked price, guest links,
  free-slot search, signed calendar feeds). Maintenance sends every notice and reminder exactly
  once — email with calendar invitations through the Mail app when installed, in-app for staff —
  and three reports cover volume, attendance and staff utilization.
