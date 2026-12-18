# Learning DDD and design patterns from this code

This guide maps domain-driven design (DDD) concepts and design patterns to the places where this repository already uses them. It lists only what the code does today. A pattern the code does not need is named as absent, not added for the sake of a demonstration. Where the code differs from the textbook form, the guide says how and why.

The [Kotlin repository](https://github.com/paracosmos/microservices-blueprint) implements the same services with the same deploy settings (`.env.prod` keys). The `Idempotency-Key` header and feature flags exist only here; the search circuit breaker exists in both, here as `crates/core/src/breaker.rs` and there with resilience4j. It has the same guide (`docs/learn-ddd-patterns.md`), and section 4 here compares the two where they solve a problem differently.

Paths are relative to the repository root. Line numbers are left out because they change.

## 1. Reading order

| Step | Read | You learn |
|---|---|---|
| 1 | [AGENTS.md](../AGENTS.md), section Architecture | Layers and the dependency rule (hexagonal architecture) |
| 2 | `services/board/domain/src/lib.rs` | Value objects and entities |
| 3 | `services/board/application/src/commands.rs`, `queries.rs` | Application services, repositories as ports, CQRS |
| 4 | `crates/core-db/src/outbox.rs`, `crates/messaging/src/` | Transactional outbox, adapters, strategy chosen by configuration |
| 5 | `services/user/contracts/src/lib.rs`, `services/board/application/src/authors.rs`, `services/board/adapters/src/events.rs` | Published language, event-carried state transfer, translation at the boundary, idempotent consumers |
| 6 | `services/board/application/src/search.rs` | A read model kept as a projection |
| 7 | `services/user/auth/src/oauth.rs`, then the Kotlin `user/auth` | Two ways to support several sign-in providers (section 4) |
| 8 | `templates/service/`, [add-service.md](add-service.md) | The same structure applied to a new service |

## 2. DDD

### 2.1 Strategic design

| Concept | Where | Note |
|---|---|---|
| Bounded context[^evans] | `services/user`, `services/board`, each with its own database | A service is one context |
| Module that can be split out | `services/user/auth` | Talks to user only through its ports (`services/user/auth/src/port.rs`); how to split it: `services/user/auth/README.md` |
| Published language[^evans] | `services/*/contracts` | Event names and payloads that other services consume. `contracts` depends on no other crate of this repository |
| Translation at the boundary | `services/board/adapters/src/events.rs` | Turns user's `MemberChanged` into board's own `AuthorSnapshot`, so board's model does not use user's types. This is a small form of an anticorruption layer[^evans] |
| Context relationship | board consumes user's events; user consumes board's `board.comment.created` | Each service exposes an open host service with a published language (its `contracts`)[^evans]. Whether the teams work as customer/supplier is an organizational question the code cannot show |

### 2.2 Tactical design

| Concept | Where | Note |
|---|---|---|
| Value object[^evans] | user: `Email`, `Nickname`, `RawPassword` (`services/user/domain/src/lib.rs`); board: `Title`, `Content`, `CommentBody`, `FileType` | Built only through checking constructors (`parse`; `RawPassword::for_verification` for sign-in), so an invalid value cannot exist. `FileType` is an enum, so every value is valid; `FileType::detect` and `declared` turn raw input into one. `RawPassword` hides itself from `Debug` |
| Entity | `User`, `Post`, `Comment`, `StoredFile` | Identity is an id string. Their `==` compares every field, not only the id (section 5) |
| Aggregate[^vernon] | `Post` and `Comment` are separate; a comment holds its `post_id` | Small aggregates; a comment refers to its post by id, as Vernon recommends[^vernon-agg] |
| Repository[^poeaa] | Ports `UserRepository` (`services/user/application/src/lib.rs`), `PostStore` (`services/board/application/src/commands.rs`), `FileRepository`; implemented in `adapters/src/*db.rs` | The application layer owns the trait; the adapter implements it with SeaORM. `PostStore` serves both `Post` and `Comment` (section 5) |
| Application service[^poeaa] | `UserService` (`services/user/application/src/lib.rs`), `BoardCommands` (`commands.rs`) | Loads, checks the rules, saves; no HTTP or SQL |
| Published events | `MemberChanged`, `CommentCreated`, `PostChanged` in `contracts` | `PostChanged` is consumed only by board's own search indexer. See section 3 for the kinds |

## 3. Architecture and integration patterns

| Pattern | Where | Note |
|---|---|---|
| Hexagonal architecture (ports and adapters)[^hex] | Crates `domain`, `application`, `adapters`, `app` per service | Cargo enforces part of the direction: a crate uses only what its manifest lists, and normal dependencies cannot form a cycle (dev-dependencies, used only by tests, can). That `domain` lists no axum or SeaORM is kept by convention (AGENTS.md); `scripts/ci/check-core.sh` checks the rules on `contracts` and `crates/*` |
| CQRS[^cqrs] | `services/board/application/src/commands.rs` and `queries.rs` | Same database, separate models. user keeps one model on purpose (AGENTS.md) |
| Read model as a projection | `services/board/application/src/search.rs` | The search index ranks; the posts shown come from the database |
| Transactional outbox[^msio-outbox] | `crates/core-db/src/outbox.rs` (write in the change's transaction), `crates/messaging/src/outbox.rs` (relay) | At least once delivery |
| Idempotent consumer[^msio-idem] | Notifications: `NotificationService::on_comment_created` stores at most one per event id (`insert_if_absent`); author copy: the `AuthorProfiles` port in `services/board/application/src/authors.rs` (implemented in `services/board/adapters/src/authors_db.rs`) stores a snapshot only if its `version` is newer | Two techniques: a key the store deduplicates, and a version check |
| Event-carried state transfer[^fowler-ed] | `MemberChanged` carries the whole public snapshot; board keeps a copy | Eventually consistent |
| Event notification[^fowler-ed] | `PostChanged` carries only the post id; the reader loads the current state | |
| Circuit breaker[^breaker] | `crates/core/src/breaker.rs`, used by the search adapter `services/board/adapters/src/search_os.rs` | Count-based, with resilience4j's states and metric names, so the Kotlin repository's resilience4j breaker exports the same series. A refused search answers 503 with `Retry-After` without calling the engine. Only search has one; the reason is in [runbook.md](runbook.md) ("Circuit breaker") |
| Idempotency key for HTTP | `crates/core/src/idempotency.rs`, [idempotency.md](idempotency.md) | IETF draft `Idempotency-Key` header |

## 4. Design patterns

| Pattern | Where | Note |
|---|---|---|
| Adapter[^guru] | Most port implementations in `adapters/` (the driven side), for example `services/board/adapters/src/search_os.rs` implements the `SearchIndex` port for OpenSearch | |
| Strategy[^guru] | Broker: `Publisher` in `crates/messaging/src/lib.rs` (AMQP or Redis Streams). File storage: `Storage` in `services/board/adapters/src/storage.rs` (Supabase or S3). Mail: `MailSender` in `services/user/adapters/src/mail.rs` (Resend or Gmail by `mail.provider`, or off with `mail.enabled: false`). Feature flags: an OpenFeature `FeatureProvider` (`FileProvider` in `crates/core/src/flags.rs`, or the library's default with `flags.provider: none`), installed in `Flags::init` | Chosen by configuration at startup. See "Strategy in Rust" below |
| Factory: simple factory and static creation method[^factory] | `Publisher::for_provider` picks an implementation from configuration (simple factory); `OAuthClients::from_config` checks the settings, then builds the clients (static creation method) | Neither is the GoF Factory Method, which subclasses override |
| Factory as a port | `BoardEventFactory` in `commands.rs` | The application layer asks for events without knowing their format |
| Decorator[^guru] | HTTP middleware: `trace_layer` in `crates/core/src/http.rs`, the idempotency middleware in `crates/core/src/idempotency.rs` | They wrap a handler and add behavior around it. tower's own `Layer` documentation describes a layer as decorating a service; axum and tower call such layers middleware |
| Dependency injection | Ports are generic parameters, put together in each `app/src/main.rs` | For example the `PasswordHasher` port gets `Argon2Hasher` in the app and a fake in tests |

**Strategy in Rust.** Traits with `async fn` methods are not dyn-compatible (see the header of `services/user/application/src/lib.rs`). There are two ways around it here. The run-time strategies `Publisher`, `Storage` and `MailSender` are enums: one variant per implementation, and each method matches on it. OpenFeature's `FeatureProvider` is a run-time strategy of another kind: a library trait written with `async_trait` (boxed futures), installed as a `dyn` provider in `Flags::init`. Some ports of this repository use the same boxed-future form to be `dyn`, such as `IdempotencyStore` (`crates/core/src/idempotency.rs`) and `MemberSessions` (`services/user/adapters/src/http.rs`); they have one production implementation and a fake in tests, so they are ports, not strategies. A strategy fixed at build time is a generic parameter.

**Sign-in providers, two forms.** Sign-in with Google and GitHub is in `services/user/auth/src/oauth.rs`. Each provider has its own routes and identity function (`google_identity`, `github_identity`); the sign-in handlers of both end in one shared function, `finish` (the link handlers in `link`). There is no strategy interface here, and the code states no reason. A likely one (an interpretation) is that with two providers a shared function (`finish`) is enough; the different identity steps (an OpenID Connect ID token, and the GitHub REST API) alone would not rule out an interface, as the Kotlin repository shows. The Kotlin repository puts the same step behind an interface, `OAuthStrategyPort`, with one implementation per provider and `OAuthClientAdapter` picking one from a map. Both are reasonable. The Kotlin form pays off as providers are added; the Rust form keeps each provider's flow in one readable place. Password sign-in (`UserService::sign_in_local`) is a different flow in both repositories and is not one of these strategies.

## 5. Where the code differs from the textbook

Each item gives the standard, why the code differs, what it does, and what to take from it. Where the code states no reason, the item says so and marks its own reading as an interpretation.

1. **`Post` has few methods.**
   - Standard: an aggregate changes its state through its own methods, which protect its rules[^evans]. A model with data and no behavior is the anemic domain model[^anemic].
   - Why: not stated in the code. A likely reason (an interpretation) is that the rules are few (only the author edits or deletes, and value limits): the value objects check the limits, and `Post::can_be_edited_by` checks the author.
   - Here: `BoardCommands::update_post` checks with `can_be_edited_by` and saves through `PostStore::update_post`. The Kotlin `Post` has `create`, `editBy` and `assertOwnedBy` instead.
   - Take away: a thin model is acceptable while the rules are this few. When rules grow, move them into methods of the aggregate.
2. **Event names are generic (`…changed`).**
   - Standard: a domain event names one specific business fact in the past tense, such as `PostEdited` or `MemberWithdrew`[^vernon].
   - Why: the doc comments say what the events are for: `BoardEventFactory::post_changed` (`services/board/application/src/commands.rs`) says readers load the post's current state (event notification), and the user contract says `MemberChanged` carries the whole public snapshot (event-carried state transfer)[^fowler-ed]. Why the names are generic is not stated in the code. A likely reason (an interpretation) is that consumers need the latest state, not what happened.
   - Here: `board.post.changed` and `user.member.changed` in the `contracts` crates. `board.comment.created` names a specific fact; likely (an interpretation) because its consumer (notifications) reacts to that fact.
   - Take away: tell domain events (facts inside a model) apart from integration events (messages between services).
3. **Aggregates do not record events.**
   - Standard: an aggregate raises domain events from its own methods[^vernon]; many frameworks also let it record them and publish them when it is saved.
   - Why: not stated in the code for the aggregates. The code states only that `BoardEventFactory` is supplied by the caller so the application layer does not depend on the event format. A likely reason (an interpretation) is that the only events are integration events with a wire format.
   - Here: `PostStore`'s post changes and `insert_comment_with_event` take the factory and write the change and its outbox row in one transaction; deleting a comment publishes no event. There are no in-process domain events: even board's own search indexer reads `board.post.changed` back through the broker as an integration event.
   - Take away: with only integration events, building them at the edge is enough. In-process domain events pay off once parts of the same service must react within the same process or transaction.
4. **Ids are strings.**
   - Standard: ids are often value objects too (`PostId`), so two kinds of id cannot be mixed up[^vernon].
   - Why: not stated in the code. A likely reason (an interpretation) is that the services are small and plain strings keep the ports simple.
   - Here: `String` everywhere. `BoardCommands::delete_comment` takes a post id, a comment id and a user id, all `&str`, so a typed id would catch a swap there.
   - Take away: a typed id is a cheap addition once mixing ids becomes a real risk.
5. **Withdrawal is a repository operation.**
   - Standard: a state change is a rule of the domain model[^evans].
   - Why: not stated in the code as a design choice; the purge's comment says its row lock makes a racing restore wait. A likely reason (an interpretation) is that withdraw and restore are each one conditional update, written with the member event in the same transaction, so the conditions in the database keep them safe under concurrent requests.
   - Here: `UserService::withdraw` calls `UserRepository::withdraw`; the condition is in the update's filters in `services/user/adapters/src/db.rs`.
   - Take away: a rule may live in a query's condition when concurrency requires it. Name it in the port's documentation, as here.
6. **One port stores two aggregates.**
   - Standard: one repository per aggregate[^evans][^vernon].
   - Why: not stated in the code. A likely reason (an interpretation) is that posts and comments are written with their outbox events through the same database adapter, so one port keeps that in one place.
   - Here: `PostStore` (`services/board/application/src/commands.rs`) loads and changes both posts and comments. The Kotlin repository splits them (`PostCommandPort`, `PostLoadPort`, `CommentCommandPort`, `CommentLoadPort`).
   - Take away: the aggregates stay separate in the domain either way; splitting the port is worthwhile when the two start to change for different reasons.
7. **Entities compare every field.**
   - Standard: an entity's equality comes from its identity, not its attributes[^evans][^vernon].
   - Why: not stated in the code. A likely reason (an interpretation) is that derived equality is convenient in tests.
   - Here: `Post`, `Comment`, `User` and `StoredFile` derive `PartialEq, Eq` over all fields, so two copies of the same post compare unequal after an edit.
   - Take away: to ask "is this the same entity?", compare ids, not the values with `==`.

## 6. Patterns that are not here

- Saga: no flow across services needs to undo a finished step. Member changes spread one way and are retried.
- Event sourcing: the state is stored, not derived from events.
- Specification: the rules are few and fit in value objects and application services.

These are left out on purpose. Add one when a feature needs it, not to demonstrate it.

[^evans]: Eric Evans, *Domain-Driven Design: Tackling Complexity in the Heart of Software*, Addison-Wesley, 2003. Part II (building blocks), Part IV (strategic design).
[^vernon]: Vaughn Vernon, *Implementing Domain-Driven Design*, Addison-Wesley, 2013. Chapters 5 (entities), 8 (domain events), 10 (aggregates), 12 (repositories).
[^vernon-agg]: Vaughn Vernon, "Effective Aggregate Design", parts I to III, 2011. <https://www.dddcommunity.org/library/vernon_2011/>
[^poeaa]: Martin Fowler, *Patterns of Enterprise Application Architecture*, Addison-Wesley, 2002. Repository, Service Layer: <https://martinfowler.com/eaaCatalog/>
[^anemic]: Martin Fowler, "AnemicDomainModel", 2003. <https://martinfowler.com/bliki/AnemicDomainModel.html>
[^fowler-ed]: Martin Fowler, "What do you mean by 'Event-Driven'?", 2017. <https://martinfowler.com/articles/201701-event-driven.html>
[^hex]: Alistair Cockburn, "Hexagonal architecture", 2005. <https://alistair.cockburn.us/hexagonal-architecture/>
[^cqrs]: Martin Fowler, "CQRS", 2011. <https://martinfowler.com/bliki/CQRS.html>
[^msio-outbox]: Chris Richardson, "Pattern: Transactional outbox", microservices.io. <https://microservices.io/patterns/data/transactional-outbox.html>
[^msio-idem]: Chris Richardson, "Pattern: Idempotent Consumer", microservices.io. <https://microservices.io/patterns/communication-style/idempotent-consumer.html>
[^breaker]: Martin Fowler, "CircuitBreaker", 2014. <https://martinfowler.com/bliki/CircuitBreaker.html>; Michael Nygard, *Release It!*, Pragmatic Bookshelf, 2007.
[^guru]: Refactoring.Guru, "Design Patterns" (Adapter, Strategy, Decorator). <https://refactoring.guru/design-patterns>
[^factory]: Refactoring.Guru, "Factory Comparison" (simple factory, creation method, static creation method, Factory Method). <https://refactoring.guru/design-patterns/factory-comparison>
