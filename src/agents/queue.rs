use std::collections::{HashMap, VecDeque};

use super::thread::ThreadId;

#[derive(Default)]
pub struct SlotQueue {
    running: HashMap<String, Vec<ThreadId>>,
    waiting: HashMap<String, VecDeque<ThreadId>>,
}

impl SlotQueue {
    pub fn try_start(&mut self, agent: &str, thread: ThreadId, limit: u32) -> bool {
        let running = self.running.entry(agent.to_string()).or_default();
        if limit == 0 || running.len() < limit as usize {
            running.push(thread);
            return true;
        }
        self.waiting
            .entry(agent.to_string())
            .or_default()
            .push_back(thread);
        false
    }

    pub fn finish(&mut self, agent: &str, thread: ThreadId) -> Option<ThreadId> {
        let running = self.running.get_mut(agent)?;
        let Some(index) = running.iter().position(|id| *id == thread) else {
            if let Some(waiting) = self.waiting.get_mut(agent) {
                waiting.retain(|id| *id != thread);
            }
            return None;
        };
        running.remove(index);
        let next = self.waiting.get_mut(agent)?.pop_front()?;
        running.push(next);
        Some(next)
    }

    pub fn release(&mut self, threads: &[(String, ThreadId)]) -> Vec<ThreadId> {
        for waiting in self.waiting.values_mut() {
            waiting.retain(|id| !threads.iter().any(|(_, thread)| thread == id));
        }
        threads
            .iter()
            .filter_map(|(agent, thread)| self.finish(agent, *thread))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_the_limit_a_new_turn_waits() {
        let mut queue = SlotQueue::default();
        let (first, second) = (ThreadId::new(), ThreadId::new());

        assert!(queue.try_start("claude", first, 1));
        assert!(!queue.try_start("claude", second, 1));
    }

    #[test]
    fn finishing_hands_the_slot_to_the_next_waiting_thread() {
        let mut queue = SlotQueue::default();
        let (first, second, third) = (ThreadId::new(), ThreadId::new(), ThreadId::new());
        queue.try_start("claude", first, 1);
        queue.try_start("claude", second, 1);
        queue.try_start("claude", third, 1);

        assert_eq!(queue.finish("claude", first), Some(second));
        assert_eq!(queue.finish("claude", second), Some(third));
        assert_eq!(queue.finish("claude", third), None);
        assert!(queue.try_start("claude", first, 1));
    }

    #[test]
    fn limits_are_per_agent() {
        let mut queue = SlotQueue::default();

        assert!(queue.try_start("claude", ThreadId::new(), 1));
        assert!(queue.try_start("pi", ThreadId::new(), 1));
    }

    #[test]
    fn limit_zero_never_queues() {
        let mut queue = SlotQueue::default();

        for _ in 0..10 {
            assert!(queue.try_start("claude", ThreadId::new(), 0));
        }
    }

    #[test]
    fn a_waiting_thread_that_gives_up_frees_no_slot() {
        let mut queue = SlotQueue::default();
        let (first, second) = (ThreadId::new(), ThreadId::new());
        queue.try_start("claude", first, 1);
        queue.try_start("claude", second, 1);

        assert_eq!(queue.finish("claude", second), None);
        assert_eq!(queue.finish("claude", first), None);
    }

    #[test]
    fn releasing_a_task_hands_its_slot_to_a_waiting_thread_of_another_task() {
        let mut queue = SlotQueue::default();
        let (running, queued, other) = (ThreadId::new(), ThreadId::new(), ThreadId::new());
        queue.try_start("claude", running, 1);
        queue.try_start("claude", queued, 1);
        queue.try_start("claude", other, 1);

        let started = queue.release(&[
            ("claude".to_string(), queued),
            ("claude".to_string(), running),
        ]);

        assert_eq!(started, vec![other]);
        assert_eq!(queue.finish("claude", other), None);
    }
}
