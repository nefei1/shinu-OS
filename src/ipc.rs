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
