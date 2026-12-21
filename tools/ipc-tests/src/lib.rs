#[path = "../../../abi/ipc.rs"]
mod ipc_abi;
#[path = "../../../src/ipc.rs"]
mod ipc;

#[cfg(test)]
mod tests {
    use super::ipc::{MAILBOX_CAPACITY, MAX_MESSAGE_LENGTH, Mailbox, Message};

    fn message(sender: u64, byte: u8) -> Message {
        Message::new(sender, &[byte]).expect("valid bounded message")
    }

    #[test]
    fn empty_queue_and_message_validation() {
        let mut mailbox = Mailbox::new();
        assert!(mailbox.is_empty());
        assert_eq!(mailbox.len(), 0);
        assert_eq!(mailbox.peek(), None);
        assert_eq!(mailbox.dequeue(), None);
        assert!(Message::new(1, &[]).is_none());
        assert!(Message::new(0, b"x").is_none());
        assert!(Message::new(1, &[0; MAX_MESSAGE_LENGTH + 1]).is_none());
        assert_eq!(
            Message::new(1, &[0; MAX_MESSAGE_LENGTH]).unwrap().len(),
            MAX_MESSAGE_LENGTH
        );
    }

    #[test]
    fn fifo_order_survives_wraparound() {
        let mut mailbox = Mailbox::new();
        let capacity = MAILBOX_CAPACITY as u8;
        let half = capacity / 2;
        for index in 0..capacity {
            mailbox.enqueue(message(100 + index as u64, index)).unwrap();
        }
        for index in 0..half {
            let item = mailbox.dequeue().unwrap();
            assert_eq!(item.sender_pid, 100 + index as u64);
            assert_eq!(item.payload(), &[index]);
        }
        for index in capacity..capacity + half {
            mailbox.enqueue(message(100 + index as u64, index)).unwrap();
        }
        for index in half..capacity + half {
            let item = mailbox.dequeue().unwrap();
            assert_eq!(item.sender_pid, 100 + index as u64);
            assert_eq!(item.payload(), &[index]);
        }
        assert!(mailbox.is_empty());
    }

    #[test]
    fn full_queue_rejects_without_overwriting_unread_messages() {
        let mut mailbox = Mailbox::new();
        for index in 0..MAILBOX_CAPACITY as u8 {
            mailbox.enqueue(message(7, index)).unwrap();
        }
        assert!(mailbox.is_full());
        assert_eq!(mailbox.enqueue(message(8, 99)), Err(()));
        for index in 0..MAILBOX_CAPACITY as u8 {
            assert_eq!(mailbox.peek().unwrap().payload(), &[index]);
            assert_eq!(mailbox.dequeue().unwrap().payload(), &[index]);
        }
        assert!(mailbox.is_empty());
    }

    #[test]
    fn peek_does_not_consume_and_clear_resets_state() {
        let mut mailbox = Mailbox::new();
        mailbox.enqueue(message(42, b'Q')).unwrap();
        assert_eq!(mailbox.peek(), mailbox.peek());
        assert_eq!(mailbox.len(), 1);
        assert_eq!(mailbox.dequeue().unwrap().sender_pid, 42);
        mailbox.enqueue(message(43, b'R')).unwrap();
        mailbox.clear();
        assert!(mailbox.is_empty());
        assert_eq!(mailbox.peek(), None);
        mailbox.enqueue(message(44, b'S')).unwrap();
        assert_eq!(mailbox.dequeue().unwrap().payload(), b"S");
    }

    #[test]
    fn sender_permissions_are_receiver_owned_and_idempotent() {
        use super::ipc::{SenderPermissionError, SenderPermissions};

        let mut permissions = SenderPermissions::<2>::new();
        assert_eq!(
            permissions.allow(0),
            Err(SenderPermissionError::InvalidSender)
        );
        assert!(permissions.is_empty());
        assert!(!permissions.permits(7));

        permissions.allow(7).unwrap();
        permissions.allow(7).unwrap();
        assert_eq!(permissions.len(), 1);
        assert!(permissions.permits(7));
        assert!(!permissions.permits(8));

        permissions.allow(8).unwrap();
        assert_eq!(permissions.len(), 2);
        assert_eq!(permissions.allow(9), Err(SenderPermissionError::Full));

        assert!(permissions.remove(7));
        assert!(!permissions.remove(7));
        assert!(!permissions.permits(7));
        permissions.allow(9).unwrap();
        assert!(permissions.permits(8));
        assert!(permissions.permits(9));

        permissions.deny(8);
        permissions.deny(1234);
        assert!(!permissions.permits(8));
        assert!(permissions.permits(9));
        permissions.clear();
        assert!(permissions.is_empty());
        assert!(!permissions.permits(9));
    }

    #[test]
    fn authorization_is_checked_before_full_mailbox_capacity() {
        use super::ipc::{AuthorizedEnqueueError, SenderPermissions, enqueue_authorized};

        let mut mailbox = Mailbox::new();
        for index in 0..MAILBOX_CAPACITY as u8 {
            mailbox.enqueue(message(7, index)).unwrap();
        }
        let mut permissions = SenderPermissions::<1>::new();

        assert_eq!(
            enqueue_authorized(&mut mailbox, &permissions, 8, &[99]),
            Err(AuthorizedEnqueueError::PermissionDenied)
        );
        assert_eq!(mailbox.len(), MAILBOX_CAPACITY);

        permissions.allow(8).unwrap();
        assert_eq!(
            enqueue_authorized(&mut mailbox, &permissions, 8, &[99]),
            Err(AuthorizedEnqueueError::QueueFull)
        );
        assert_eq!(mailbox.len(), MAILBOX_CAPACITY);
        permissions.deny(8);
        assert_eq!(
            enqueue_authorized(&mut mailbox, &permissions, 8, &[100]),
            Err(AuthorizedEnqueueError::PermissionDenied)
        );
        assert_eq!(mailbox.len(), MAILBOX_CAPACITY);
        for index in 0..MAILBOX_CAPACITY as u8 {
            assert_eq!(mailbox.dequeue().unwrap().payload(), &[index]);
        }
    }
}
