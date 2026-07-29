//! Scope - owns tasks and is itself a Future

use core::future::Future;
use core::pin::Pin;
use core::task::Context;
use core::task::Poll;

use heapless::Vec;

use crate::error::CfsError;
use crate::runtime::task::Task;

/// A scope that can spawn and manage multiple tasks
#[must_use]
pub struct Scope<'a, const MAX_TASK_SIZE: usize = 512, const MAX_TASKS: usize = 8> {
    tasks: Vec<Task<'a, MAX_TASK_SIZE>, MAX_TASKS>,
}

impl<'a, const MAX_TASK_SIZE: usize, const MAX_TASKS: usize> Scope<'a, MAX_TASK_SIZE, MAX_TASKS> {
    /// Create a new Scope
    pub fn new() -> Self {
        Self { tasks: Vec::new() }
    }

    /// Spawn a task into this scope
    pub fn spawn<F>(&mut self, future: F) -> Result<(), CfsError>
    where
        F: Future<Output = Result<(), CfsError>> + 'a,
    {
        self.tasks
            .push(Task::new(future))
            .map_err(|_| CfsError::TaskPoolFull)
    }

    /// Polls the active tasks and returns when one task completes.
    ///
    /// Completed tasks are removed so their capacity can be reused.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), CfsError>> {
        let mut i = self.tasks.len();
        while i > 0 {
            i -= 1;
            match self.tasks[i].poll(cx) {
                Poll::Ready(result) => {
                    self.tasks.swap_remove(i);
                    return Poll::Ready(result);
                }
                Poll::Pending => {}
            }
        }
        Poll::Pending
    }

    /// Returns whether the scope has no active tasks.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Returns whether the scope has no capacity for another task.
    pub fn is_full(&self) -> bool {
        self.tasks.is_full()
    }
}

// Make Scope itself a Future that completes when all tasks complete
impl<'a, const MAX_TASK_SIZE: usize, const MAX_TASKS: usize> Future
    for Scope<'a, MAX_TASK_SIZE, MAX_TASKS>
{
    type Output = Result<(), CfsError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.tasks.is_empty() {
            return Poll::Pending;
        }

        let mut i = self.tasks.len();
        while i > 0 {
            i -= 1;
            match self.tasks[i].poll(cx) {
                Poll::Ready(Ok(())) => {
                    self.tasks.swap_remove(i);
                }
                Poll::Ready(Err(error)) => {
                    self.tasks.swap_remove(i);
                    return Poll::Ready(Err(error));
                }
                Poll::Pending => {}
            }
        }

        if self.tasks.is_empty() {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future;
    use core::task::Waker;

    #[test]
    fn poll_next_removes_completed_tasks_and_reuses_capacity() {
        let mut scope = Scope::<64, 1>::new();
        scope.spawn(future::ready(Ok(()))).unwrap();

        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        assert!(matches!(scope.poll_next(&mut context), Poll::Ready(Ok(()))));
        assert!(scope.is_empty());

        scope.spawn(future::ready(Ok(()))).unwrap();
        assert!(matches!(scope.poll_next(&mut context), Poll::Ready(Ok(()))));
    }
}
