use super::*;

/// The coordinator submits one ordered plan at a time. The shared pool
/// joins outstanding journal work before any capture input can be retired.
pub(super) struct PlanWriter {
    queue: Arc<WorkQueue<Plan>>,
    persist: Arc<dyn Fn(Plan) + Send + Sync>,
    pub receiver: tokio::sync::mpsc::Receiver<Result<(Plan, u64)>>,
}
impl PlanWriter {
    pub fn new(
        directory: &Path,
        master: &MasterKey,
        operation: Uuid,
        stop: Arc<AtomicBool>,
        counters: Arc<Counters>,
        queue: Arc<WorkQueue<Plan>>,
    ) -> Self {
        let directory = directory.join("plans");
        let master = master.clone();
        let (results, receiver) = tokio::sync::mpsc::channel(1);
        let stopped = stop;
        let persist = Arc::new(move |plan: Plan| {
            let _ = &counters;
            if stopped.load(Ordering::Acquire) {
                return;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let started = Instant::now();
                #[cfg(test)]
                if let Some(hooks) = &counters.hooks {
                    hooks.before_plan(plan.index, &stopped)?;
                }
                write_batch(
                    &directory.join(format!("{}.enc", plan.index)),
                    &format!("backup-stream:{operation}:plan:{}", plan.index),
                    &master,
                    &plan,
                )?;
                #[cfg(test)]
                if let Some(hooks) = &counters.hooks {
                    hooks.after_plan(plan.index, &stopped)?;
                }
                Ok((plan, elapsed_ms(started)))
            }))
            .unwrap_or_else(|_| Err(StateError::Storage("plan writer panicked".into())));
            let _ = results.blocking_send(result);
        });
        Self {
            queue,
            persist,
            receiver,
        }
    }

    pub fn submit(&self, plan: Plan) -> Result<()> {
        let persist = self.persist.clone();
        self.queue.persist(Box::new(move || persist(plan)))
    }
}
