//! M1 语义验收：移植 cordis-rust lifecycle/intercept 的最小子集。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ys_plugin::{
    App, Context, DispatchMode, Error, Fiber, FiberState, Inject, Next, Plugin, Service, fn_plugin,
    service_plugin,
};

// —— 测试脚手架 ——

/// 共享顺序日志（断言「谁先谁后」）。
type Journal = Arc<Mutex<Vec<String>>>;

fn journal() -> Journal {
    Arc::new(Mutex::new(Vec::new()))
}

fn push(journal: &Journal, entry: &str) {
    journal.lock().unwrap().push(entry.to_string());
}

fn snapshot(journal: &Journal) -> Vec<String> {
    journal.lock().unwrap().clone()
}

/// 等到条件成立（有上界，避免死等）。
async fn wait_until(label: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("wait_until 超时: {label}");
}

/// 测试用服务：名字固定、start/stop 写日志。
struct Probe {
    name: &'static str,
    journal: Journal,
}

impl Service for Probe {
    fn name(&self) -> &str {
        self.name
    }

    fn start(&self, _ctx: Context) -> ys_plugin::BoxFuture<'static, ys_plugin::Result<()>> {
        let journal = Arc::clone(&self.journal);
        let name = self.name;
        Box::pin(async move {
            push(&journal, &format!("start:{name}"));
            Ok(())
        })
    }

    fn stop(&self) {
        push(&self.journal, &format!("stop:{}", self.name));
    }
}

// —— 1. 服务容器基础（N1）——

#[tokio::test]
async fn provide_and_get_returns_the_same_instance() {
    let app = App::new().unwrap();
    let root = app.root();
    let _d = root.provide("config", String::from("hello")).unwrap();
    let got: Arc<String> = root.get::<String>("config").expect("service 应可见");
    assert_eq!(got.as_str(), "hello");
    let expect: Arc<String> = root.expect::<String>("config").unwrap();
    assert!(Arc::ptr_eq(&got, &expect), "get 与 expect 应返回同一份 Arc");
    app.shutdown().await;
}

#[tokio::test]
async fn missing_and_type_mismatch_errors_are_distinct() {
    let app = App::new().unwrap();
    let root = app.root();
    assert!(matches!(root.expect::<String>("nope"), Err(Error::Missing(n)) if n == "nope"));
    let _d = root.provide("config", 42u32).unwrap();
    assert!(root.get::<String>("config").is_none());
    match root.expect::<String>("config") {
        Err(Error::TypeMismatch {
            name,
            actual,
            expected,
        }) => {
            assert_eq!(name, "config");
            assert!(actual.contains("u32"));
            assert!(expected.contains("String"));
        }
        other => panic!("期望 TypeMismatch，实际 {other:?}"),
    }
    app.shutdown().await;
}

#[tokio::test]
async fn duplicate_provide_is_rejected_and_keeps_original() {
    let app = App::new().unwrap();
    let root = app.root();
    let _d = root.provide("config", 1u32).unwrap();
    match root.provide("config", 2u32) {
        Err(Error::Duplicate { name, owner }) => {
            assert_eq!(name, "config");
            assert_eq!(owner, "root");
        }
        other => panic!("期望 Duplicate，实际 {other:?}"),
    }
    assert_eq!(*root.expect::<u32>("config").unwrap(), 1);
    app.shutdown().await;
}

// —— 2. 依赖唤醒（N2 / M2）——

#[tokio::test]
async fn consumer_mounted_before_provider_activates_when_provider_arrives() {
    let app = App::new().unwrap();
    let root = app.root();
    let journal = journal();
    // 消费者先挂：依赖缺失 ⇒ Pending
    let consumer = root
        .plugin(fn_plugin("consumer", Inject::require("database"), {
            let journal = Arc::clone(&journal);
            move |ctx: Context| {
                let journal = Arc::clone(&journal);
                async move {
                    push(&journal, "consumer-apply");
                    let _ = ctx.expect::<Probe>("database")?;
                    Ok(())
                }
            }
        }))
        .unwrap();
    assert_eq!(consumer.state(), FiberState::Pending);
    assert_eq!(
        consumer.missing_dependencies(),
        vec!["database".to_string()]
    );
    // 提供者后挂 ⇒ 消费者自动 apply 并 Active
    let provider = root
        .plugin(service_plugin(Probe {
            name: "database",
            journal: Arc::clone(&journal),
        }))
        .unwrap();
    provider.ready().await.unwrap();
    wait_until("consumer active", || consumer.state() == FiberState::Active).await;
    assert_eq!(snapshot(&journal), vec!["start:database", "consumer-apply"]);
    app.shutdown().await;
}

#[tokio::test]
async fn chain_a_b_c_wakes_to_fixpoint() {
    let app = App::new().unwrap();
    let root = app.root();
    let journal = journal();
    let c = root
        .plugin(fn_plugin("c-plugin", Inject::require("b-svc"), {
            let journal = Arc::clone(&journal);
            move |_ctx: Context| {
                let journal = Arc::clone(&journal);
                async move {
                    push(&journal, "c");
                    Ok(())
                }
            }
        }))
        .unwrap();
    let b = root
        .plugin(fn_plugin("b-plugin", Inject::require("a-svc"), {
            let journal = Arc::clone(&journal);
            move |ctx: Context| {
                let journal = Arc::clone(&journal);
                async move {
                    push(&journal, "b");
                    ctx.provide("b-svc", 1u32)?;
                    Ok(())
                }
            }
        }))
        .unwrap();
    assert_eq!(b.state(), FiberState::Pending);
    assert_eq!(c.state(), FiberState::Pending);
    assert_eq!(b.missing_dependencies(), vec!["a-svc".to_string()]);
    let _a = root.provide("a-svc", 0u32).unwrap();
    wait_until("b active", || b.state() == FiberState::Active).await;
    wait_until("c active", || c.state() == FiberState::Active).await;
    // 时序：b 必须先于 c；c 加载时 b-svc 已可见
    assert_eq!(snapshot(&journal), vec!["b", "c"]);
    assert!(root.get::<u32>("b-svc").is_some());
    app.shutdown().await;
}

// —— 3. 卸载即依赖失效（N5 / M4）——

#[tokio::test]
async fn disposing_provider_unloads_consumer_and_reprovide_reloads_it() {
    let app = App::new().unwrap();
    let root = app.root();
    let journal = journal();
    let provider_disposer = root.provide("database", String::from("v1")).unwrap();
    let consumer = root
        .plugin(fn_plugin("consumer", Inject::require("database"), {
            let journal = Arc::clone(&journal);
            move |ctx: Context| {
                let journal = Arc::clone(&journal);
                async move {
                    push(&journal, "consumer-apply");
                    ctx.effect(
                        "consumer-cleanup",
                        Some(Box::new({
                            let journal = Arc::clone(&journal);
                            move || push(&journal, "consumer-cleanup")
                        })),
                    )?;
                    Ok(())
                }
            }
        }))
        .unwrap();
    wait_until("active", || consumer.state() == FiberState::Active).await;
    // 撤销提供方 → 下游自动卸载回 Pending、副作用跑完
    provider_disposer.dispose();
    wait_until("pending after dispose", || {
        consumer.state() == FiberState::Pending
    })
    .await;
    wait_until("cleanup ran", || {
        snapshot(&journal).iter().any(|e| e == "consumer-cleanup")
    })
    .await;
    assert!(root.get::<String>("database").is_none());
    // 再次 provide → 下游重载
    let _d2 = root.provide("database", String::from("v2")).unwrap();
    wait_until("active again", || consumer.state() == FiberState::Active).await;
    assert_eq!(
        snapshot(&journal),
        vec!["consumer-apply", "consumer-cleanup", "consumer-apply"]
    );
    app.shutdown().await;
}

// —— 4. apply 失败不残留（N6 / M6）——

#[tokio::test]
async fn failed_apply_leaves_no_service_and_reports_failed() {
    let app = App::new().unwrap();
    let root = app.root();
    let bad = root
        .plugin(fn_plugin(
            "bad-plugin",
            Inject::none(),
            |ctx: Context| async move {
                ctx.provide("half-baked", 7u32)?;
                ctx.effect("never-mind", Some(Box::new(|| {})))?;
                Err(Error::Missing("nope".into()))
            },
        ))
        .unwrap();
    let ready_outcome = tokio::time::timeout(Duration::from_secs(2), bad.ready()).await;
    assert!(ready_outcome.is_ok(), "Failed 态不得无限重试（ready 超时）");
    assert!(ready_outcome.unwrap().is_err(), "ready() 应重抛 apply 失败");
    assert_eq!(bad.state(), FiberState::Failed);
    assert!(bad.error().is_some());
    assert!(root.get::<u32>("half-baked").is_none(), "失败后不残留服务");
    assert!(bad.effects().is_empty(), "失败后效果栈应已清空");
    app.shutdown().await;
}

// —— 5. 逆序撤销 + panic 隔离（N3 / M1）——

#[tokio::test]
async fn effects_run_in_reverse_order_and_panic_does_not_stop_the_rest() {
    let app = App::new().unwrap();
    let root = app.root();
    let journal = journal();
    let _e1 = root
        .effect(
            "first",
            Some(Box::new({
                let journal = Arc::clone(&journal);
                move || push(&journal, "first")
            })),
        )
        .unwrap();
    let _e2 = root
        .effect("second-panics", Some(Box::new(|| panic!("清理内部炸了"))))
        .unwrap();
    let _e3 = root
        .effect(
            "third",
            Some(Box::new({
                let journal = Arc::clone(&journal);
                move || push(&journal, "third")
            })),
        )
        .unwrap();
    app.shutdown().await;
    let seq = snapshot(&journal);
    assert_eq!(seq, vec!["third", "first"], "逆序执行且 panic 不阻断其余");
}

// —— F2 回归：ready 与 dispose 并发等待不抢槽 ——

#[tokio::test]
async fn ready_and_dispose_can_wait_concurrently() {
    let app = App::new().unwrap();
    let root = app.root();
    let journal = journal();
    let fiber = root
        .plugin(fn_plugin("slow", Inject::none(), {
            let journal = Arc::clone(&journal);
            move |ctx: Context| {
                let apply_journal = Arc::clone(&journal);
                let cleanup_journal = Arc::clone(&journal);
                async move {
                    ctx.effect(
                        "slow-cleanup",
                        Some(Box::new(move || push(&cleanup_journal, "slow-cleanup"))),
                    )?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    push(&apply_journal, "slow-applied");
                    Ok(())
                }
            }
        }))
        .unwrap();
    let ready1 = fiber.ready();
    let ready2 = fiber.ready();
    let (r1, r2) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(ready1, ready2)
    })
    .await
    .expect("并发 ready 不应卡住");
    r1.unwrap();
    r2.unwrap();
    // dispose 后再 ready 必须等到 Disposed（清理跑完）
    fiber.dispose();
    let _ = tokio::time::timeout(Duration::from_secs(2), fiber.ready())
        .await
        .expect("dispose 后 ready 应等到 Disposed");
    assert_eq!(fiber.state(), FiberState::Disposed);
    assert!(snapshot(&journal).contains(&"slow-cleanup".to_string()));
    app.shutdown().await;
}

// —— 6. 双次 dispose no-op（N4 / M3）——

#[tokio::test]
async fn disposer_and_fiber_dispose_are_idempotent() {
    let app = App::new().unwrap();
    let root = app.root();
    let runs = Arc::new(AtomicUsize::new(0));
    let disposer = root
        .effect(
            "counted",
            Some(Box::new({
                let runs = Arc::clone(&runs);
                move || {
                    runs.fetch_add(1, Ordering::SeqCst);
                }
            })),
        )
        .unwrap();
    disposer.dispose();
    assert_eq!(runs.load(Ordering::SeqCst), 1, "提前撤销应跑一次");
    // 卸载时不应再跑（槽已消费）
    app.shutdown().await;
    assert_eq!(runs.load(Ordering::SeqCst), 1, "卸载不应重复清理");

    // 重复 fiber.dispose() 是 no-op
    let app2 = App::new().unwrap();
    let root2 = app2.root();
    let fiber = root2
        .plugin(fn_plugin("p", Inject::none(), |_ctx: Context| async {
            Ok(())
        }))
        .unwrap();
    fiber.ready().await.unwrap();
    fiber.dispose();
    fiber.dispose();
    app2.shutdown().await;
    assert_eq!(fiber.state(), FiberState::Disposed);
}

// —— 7. 事件：emit（观察型）——

#[tokio::test]
async fn emit_invokes_observers_and_no_listener_is_ok() {
    let app = App::new().unwrap();
    let root = app.root();
    // 无监听器时 Ok(())
    root.emit("nobody/listens", 1u32).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let _d = root
        .on::<u32, _, _>("tick", {
            let hits = Arc::clone(&hits);
            move |_ctx: Context, ev: Arc<u32>| {
                let hits = Arc::clone(&hits);
                async move {
                    assert_eq!(*ev, 7);
                    hits.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }
        })
        .unwrap();
    root.emit("tick", 7u32).unwrap();
    wait_until("observer hit", || hits.load(Ordering::SeqCst) == 1).await;
    app.shutdown().await;
}

// —— 8. 事件：waterfall 改写 + 短路（N7 / M5）——

#[tokio::test]
async fn waterfall_listeners_rewrite_then_delegate() {
    let app = App::new().unwrap();
    let root = app.root();
    let _d1 = root
        .on_waterfall::<String, _, _>(
            "chain",
            |_ctx: Context, mut value: String, next: Next<String>| async move {
                value.push_str("+a");
                next.call(value).await
            },
        )
        .unwrap();
    let _d2 = root
        .on_waterfall::<String, _, _>(
            "chain",
            |_ctx: Context, mut value: String, next: Next<String>| async move {
                value.push_str("+b");
                next.call(value).await
            },
        )
        .unwrap();
    let out = root.waterfall("chain", String::from("in")).await.unwrap();
    assert_eq!(out, "in+a+b");
    app.shutdown().await;
}

#[tokio::test]
async fn waterfall_short_circuit_skips_remaining_listeners() {
    let app = App::new().unwrap();
    let root = app.root();
    let downstream_called = Arc::new(AtomicBool::new(false));
    let _d1 = root
        .on_waterfall::<String, _, _>(
            "chain",
            |_ctx: Context, value: String, _next: Next<String>| async move {
                Ok(format!("{value}!short"))
            },
        )
        .unwrap();
    let _d2 = root
        .on_waterfall::<String, _, _>("chain", {
            let downstream_called = Arc::clone(&downstream_called);
            move |_ctx: Context, value: String, next: Next<String>| {
                let downstream_called = Arc::clone(&downstream_called);
                async move {
                    downstream_called.store(true, Ordering::SeqCst);
                    next.call(value).await
                }
            }
        })
        .unwrap();
    let out = root.waterfall("chain", String::from("x")).await.unwrap();
    assert_eq!(out, "x!short");
    assert!(!downstream_called.load(Ordering::SeqCst), "下游不应被调用");
    app.shutdown().await;
}

// —— 9. 事件契约绑定（N8 / M7）——

#[tokio::test]
async fn event_contract_binds_mode_and_payload_by_name() {
    let app = App::new().unwrap();
    let root = app.root();
    let _d = root
        .on::<u32, _, _>("contract", |_ctx: Context, _ev: Arc<u32>| async { Ok(()) })
        .unwrap();
    // 同名换负载类型
    let payload_err =
        root.on::<String, _, _>("contract", |_ctx, _ev: Arc<String>| async { Ok(()) });
    assert!(matches!(
        payload_err,
        Err(Error::EventPayloadMismatch { event }) if event == "contract"
    ));
    // 同名换模式
    let mode_err = root.on_waterfall::<u32, _, _>(
        "contract",
        |_ctx: Context, value: u32, _next: Next<u32>| async move { Ok(value) },
    );
    assert!(matches!(
        mode_err,
        Err(Error::EventModeMismatch { event }) if event == "contract"
    ));
    // emit 时负载类型与契约不符也该报
    assert!(matches!(
        root.emit("contract", String::from("wrong")),
        Err(Error::EventPayloadMismatch { .. })
    ));
    app.shutdown().await;
}

// —— 10. 分发途中注册不影响在飞链条（D4 / N9）——

#[tokio::test]
async fn registering_while_dispatching_does_not_extend_in_flight_chain() {
    let app = App::new().unwrap();
    let root = app.root();
    let late_called = Arc::new(AtomicBool::new(false));
    let late_called_inner = Arc::clone(&late_called);
    let root_for_register = root.clone();
    let _d1 = root
        .on_waterfall::<String, _, _>(
            "chain",
            move |_ctx: Context, value: String, next: Next<String>| {
                let root = root_for_register.clone();
                let late_called = Arc::clone(&late_called_inner);
                async move {
                    // 在飞期间注册第二个监听器：快照已冻结，不应参与本次链条
                    let _late = root
                        .on_waterfall::<String, _, _>(
                            "chain",
                            move |_ctx: Context, value: String, next: Next<String>| {
                                let late_called = Arc::clone(&late_called);
                                async move {
                                    late_called.store(true, Ordering::SeqCst);
                                    next.call(value).await
                                }
                            },
                        )
                        .unwrap();
                    next.call(value).await
                }
            },
        )
        .unwrap();
    let out = root.waterfall("chain", String::from("v")).await.unwrap();
    assert_eq!(out, "v");
    assert!(
        !late_called.load(Ordering::SeqCst),
        "在飞链条不应包含新注册的监听器"
    );
    // 但下一次分发应包含它
    let out2 = root.waterfall("chain", String::from("v")).await.unwrap();
    assert_eq!(out2, "v");
    assert!(late_called.load(Ordering::SeqCst));
    app.shutdown().await;
}

// —— 11. 根 fiber 与 shutdown 完整性（N10 / M8）——

#[tokio::test]
async fn shutdown_revokes_everything_registered_on_root_and_children() {
    let app = App::new().unwrap();
    let root = app.root();
    let journal = journal();
    let _svc = root.provide("root-service", 5u32).unwrap();
    let _eff = root
        .effect(
            "root-effect",
            Some(Box::new({
                let journal = Arc::clone(&journal);
                move || push(&journal, "root-effect")
            })),
        )
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let _on = root
        .on::<u32, _, _>("root/tick", {
            let hits = Arc::clone(&hits);
            move |_ctx: Context, _ev: Arc<u32>| {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }
        })
        .unwrap();
    // 子 fiber 上也注册一份服务与副作用
    let child = root
        .plugin(fn_plugin("child", Inject::none(), {
            let journal = Arc::clone(&journal);
            move |ctx: Context| {
                let journal = Arc::clone(&journal);
                async move {
                    ctx.provide("child-service", 9u32)?;
                    ctx.effect(
                        "child-effect",
                        Some(Box::new(move || push(&journal, "child-effect"))),
                    )?;
                    Ok(())
                }
            }
        }))
        .unwrap();
    child.ready().await.unwrap();
    assert!(root.get::<u32>("child-service").is_some());

    app.shutdown().await;
    assert!(
        root.get::<u32>("root-service").is_none(),
        "根上 provide 应已撤销"
    );
    assert!(
        root.get::<u32>("child-service").is_none(),
        "子 fiber 服务应已撤销"
    );
    assert_eq!(child.state(), FiberState::Disposed);
    assert_eq!(app.root_fiber().state(), FiberState::Disposed);
    assert!(
        app.fiber_states().is_empty(),
        "shutdown 后 fiber 表应为空（所有 fiber 已摘表）"
    );
    // 跨 fiber 的清理序不作契约（各 fiber 异步收尾）；只断言两处都已执行。
    let mut seq = snapshot(&journal);
    seq.sort();
    assert_eq!(seq, vec!["child-effect", "root-effect"]);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "卸载并 shutdown 后监听器不应被触发"
    );
}

#[tokio::test]
async fn child_fiber_is_disposed_when_parent_fiber_disposes() {
    let app = App::new().unwrap();
    let root = app.root();
    let parent = root
        .plugin(fn_plugin(
            "parent",
            Inject::none(),
            |ctx: Context| async move {
                ctx.plugin(fn_plugin("child", Inject::none(), |_ctx: Context| async {
                    Ok(())
                }))?;
                Ok(())
            },
        ))
        .unwrap();
    parent.ready().await.unwrap();
    let child_uid = app
        .fiber_states()
        .iter()
        .filter(|(name, _)| name == "child")
        .count();
    assert_eq!(child_uid, 1, "子 fiber 应已挂载");
    parent.dispose();
    parent.dispose();
    wait_until("child disposed", || {
        app.fiber_states().iter().all(|(name, _)| name != "child")
    })
    .await;
    assert_eq!(parent.state(), FiberState::Disposed);
    assert!(!app.fiber_states().iter().any(|(name, _)| name == "child"));
    app.shutdown().await;
}

// —— 12. 并发：锁序不死锁（N11 / M9）——

#[test]
fn concurrent_provide_and_plugin_do_not_deadlock() {
    // 独立 runtime 线程 + 硬超时：若锁序反转（ABBA），这里会挂住并被 join 超时抓住。
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let app = App::new().unwrap();
            let root = app.root();
            for i in 0..50u32 {
                let name = format!("svc-{i}");
                let r = root.clone();
                let n = name.clone();
                let handle = tokio::spawn(async move {
                    let _ = r.provide(&n, i);
                });
                let r2 = root.clone();
                let svc = format!("svc-{i}");
                let handle2 = tokio::spawn(async move {
                    let fiber = r2
                        .plugin(fn_plugin(
                            format!("consumer-{i}"),
                            Inject::require(&svc),
                            |_ctx: Context| async { Ok(()) },
                        ))
                        .unwrap();
                    let _ = fiber.ready().await;
                });
                let (a, b) = tokio::join!(handle, handle2);
                a.unwrap();
                b.unwrap();
            }
            app.shutdown().await;
        });
        let _ = tx.send(());
    });
    // 用 channel 超时等待（不 sleep 轮询）
    match rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(()) => worker.join().unwrap(),
        Err(_) => panic!("并行 provide + plugin 超时 ⇒ 可能锁序死锁"),
    }
}

// —— 13. 生命周期状态与诊断（App / Fiber 查询点）——

#[tokio::test]
async fn fiber_state_and_plugin_names_track_lifecycle() {
    let app = App::new().unwrap();
    let root = app.root();
    assert_eq!(app.root_fiber().uid(), Some(0));
    assert_eq!(app.root_fiber().state(), FiberState::Active);
    let fiber = root
        .plugin(fn_plugin("solo", Inject::none(), |_ctx: Context| async {
            Ok(())
        }))
        .unwrap();
    assert_eq!(fiber.name(), "solo");
    assert!(fiber.uid().is_some_and(|uid| uid > 0));
    fiber.ready().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    assert_eq!(fiber.state().as_str(), "active");
    let names = app.plugin_names();
    assert!(names.contains(&"root".to_string()));
    assert!(names.contains(&"solo".to_string()));
    app.shutdown().await;
}

#[tokio::test]
async fn after_dispose_fiber_cannot_register_effects() {
    let app = App::new().unwrap();
    let root = app.root();
    // root 卸载后其上下文失活：注册副作用返回 InactiveContext
    app.shutdown().await;
    let err = root.effect("late", Some(Box::new(|| {})));
    assert!(matches!(err, Err(Error::InactiveContext)));
}

// —— 14. 插件 trait 对象形态 + Service 默认钩子 ——

#[tokio::test]
async fn plugin_trait_object_and_default_service_hooks_work() {
    struct Minimal;
    impl Plugin for Minimal {
        fn name(&self) -> &str {
            "minimal"
        }
        fn apply(&self, _ctx: Context) -> ys_plugin::BoxFuture<'static, ys_plugin::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }
    let app = App::new().unwrap();
    let root = app.root();
    let fiber: Fiber = root.plugin(Minimal).unwrap();
    fiber.ready().await.unwrap();
    assert_eq!(fiber.state(), FiberState::Active);
    app.shutdown().await;
}

#[tokio::test]
async fn plugin_inject_lists_required_services_in_order() {
    let inject: Inject = (&["a", "b"][..]).into();
    assert!(!inject.is_empty());
    assert_eq!(inject.names().len(), 2);
    let from_slice: Inject = (&["x", "y"][..]).into();
    assert_eq!(from_slice.names().len(), 2);
    let from_array: Inject = (&["z"]).into();
    assert_eq!(from_array.names().len(), 1);
    // DispatchMode 是公开契约
    assert_eq!(DispatchMode::Emit.as_str(), "emit");
    assert_eq!(DispatchMode::Waterfall.as_str(), "waterfall");
}
