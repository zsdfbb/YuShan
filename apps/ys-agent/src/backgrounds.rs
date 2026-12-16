//! 后台命令的**进程级**上下文（注册表 + 会话槽）：**克隆共享同一份** —— 工具表建表期冻结而会话 id 运行期变，故 id 住共享槽、由工具调用时读。

use std::sync::Arc;

use ys_tool::SessionSlot;
use ys_tools_basic::BackgroundTasks;

#[derive(Clone)]
pub struct BackgroundContext {
    /// 后台命令注册表（进程级）—— 条目按会话过滤。
    tasks: Arc<BackgroundTasks>,
    /// 当前会话 id 的共享槽。
    session: SessionSlot,
}

impl BackgroundContext {
    /// 装配上下文 —— 注册表与会话槽。
    pub fn new(tasks: Arc<BackgroundTasks>, session: SessionSlot) -> Self {
        Self { tasks, session }
    }

    /// 注册表（进程级）—— 清理点用它杀后台进程组。
    pub fn tasks(&self) -> &Arc<BackgroundTasks> {
        &self.tasks
    }

    /// 会话槽 —— 工具读它拿当前会话 id（**运行时读**，不是建表期冻结）。
    pub fn session(&self) -> &SessionSlot {
        &self.session
    }

    /// 当前会话 id。
    pub fn session_id(&self) -> String {
        self.session.get()
    }
}
