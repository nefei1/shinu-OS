/// Fixed-size, allocation-free message passing for isolated user processes.
pub const MAILBOX_CAPACITY: usize = 16;
pub const MAX_MESSAGE_LENGTH: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Message {
    pub sender_pid: u64,
    length: u8,
    payload: [u8; MAX_MESSAGE_LENGTH],
}

impl Message {
    pub fn new(sender_pid: u64, payload: &[u8]) -> Option<Self> {
        if sender_pid == 0 || payload.is_empty() || payload.len() > MAX_MESSAGE_LENGTH {
            return None;
        }
        let mut message = Self {
            sender_pid,
            length: payload.len() as u8,
            payload: [0; MAX_MESSAGE_LENGTH],
        };
        message.payload[..payload.len()].copy_from_slice(payload);
        Some(message)
    }

    pub const fn len(&self) -> usize {
        self.length as usize
    }

    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload[..self.len()]
    }
}

#[derive(Clone, Copy)]
pub struct Mailbox {
    entries: [Option<Message>; MAILBOX_CAPACITY],
    head: usize,
    count: usize,
}

impl Mailbox {
    pub const fn new() -> Self {
        Self {
            entries: [None; MAILBOX_CAPACITY],
            head: 0,
            count: 0,
        }
    }

    pub fn clear(&mut self) {
        self.entries = [None; MAILBOX_CAPACITY];
        self.head = 0;
        self.count = 0;
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub const fn is_full(&self) -> bool {
        self.count == MAILBOX_CAPACITY
    }

    pub fn enqueue(&mut self, message: Message) -> Result<(), ()> {
        if self.is_full() {
            return Err(());
        }
        let tail = (self.head + self.count) % MAILBOX_CAPACITY;
        self.entries[tail] = Some(message);
        self.count += 1;
        Ok(())
    }

    pub fn peek(&self) -> Option<Message> {
        if self.is_empty() {
            None
        } else {
            self.entries[self.head]
        }
    }

    pub fn dequeue(&mut self) -> Option<Message> {
        if self.is_empty() {
            return None;
        }
        let message = self.entries[self.head].take();
        self.head = (self.head + 1) % MAILBOX_CAPACITY;
        self.count -= 1;
        message
    }
}


/// A receiver-owned, fixed-capacity list of process IDs allowed to send to a mailbox.
#[derive(Clone, Copy)]
pub struct SenderPermissions<const CAPACITY: usize> {
    process_ids: [u64; CAPACITY],
    length: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SenderPermissionError {
    InvalidSender,
    Full,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthorizedEnqueueError {
    PermissionDenied,
    QueueFull,
    InvalidMessage,
}

impl<const CAPACITY: usize> SenderPermissions<CAPACITY> {
    pub const fn new() -> Self {
        Self {
            process_ids: [0; CAPACITY],
            length: 0,
        }
    }

    /// Adds a sender. Repeated grants are idempotent and do not consume capacity.
    pub fn allow(&mut self, process_id: u64) -> Result<(), SenderPermissionError> {
        if process_id == 0 {
            return Err(SenderPermissionError::InvalidSender);
        }
        if self.permits(process_id) {
            return Ok(());
        }
        if self.length == CAPACITY {
            return Err(SenderPermissionError::Full);
        }
        self.process_ids[self.length] = process_id;
        self.length += 1;
        Ok(())
    }

    /// Revokes a sender. An absent (including stale) PID is a successful no-op.
    pub fn deny(&mut self, process_id: u64) {
        self.remove(process_id);
    }

    /// Removes a sender during process teardown. Returns whether an entry existed.
    pub fn remove(&mut self, process_id: u64) -> bool {
        let Some(index) = self.process_ids[..self.length]
            .iter()
            .position(|candidate| *candidate == process_id)
        else {
            return false;
        };
        self.length -= 1;
        self.process_ids[index] = self.process_ids[self.length];
        self.process_ids[self.length] = 0;
        true
    }

    pub fn permits(&self, process_id: u64) -> bool {
        process_id != 0
            && self.process_ids[..self.length]
                .iter()
                .any(|candidate| *candidate == process_id)
    }

    pub fn clear(&mut self) {
        self.process_ids = [0; CAPACITY];
        self.length = 0;
    }

    pub const fn len(&self) -> usize {
        self.length
    }

    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }
}

/// Checks receiver authorization before inspecting or mutating mailbox capacity.
pub fn enqueue_authorized<const CAPACITY: usize>(
    mailbox: &mut Mailbox,
    permissions: &SenderPermissions<CAPACITY>,
    sender_pid: u64,
    payload: &[u8],
) -> Result<(), AuthorizedEnqueueError> {
    if !permissions.permits(sender_pid) {
        return Err(AuthorizedEnqueueError::PermissionDenied);
    }
    let message = Message::new(sender_pid, payload)
        .ok_or(AuthorizedEnqueueError::InvalidMessage)?;
    mailbox
        .enqueue(message)
        .map_err(|()| AuthorizedEnqueueError::QueueFull)
}
