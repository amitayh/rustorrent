use super::*;

#[test]
fn address_that_is_found_again_keeps_its_state() {
    let mut client = Client::with_default_config((1, 1));
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
    assert_eq!(client.find(ADDR), []);
    assert_eq!(client.find(OTHER_ADDR), [client.dial(OTHER_ADDR)]);

    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.find(ADDR), []);

    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.wait(59), []);
    assert_eq!(client.find(ADDR), []);
    assert_eq!(client.wait(1), [client.dial(ADDR)]);
}

#[test]
fn address_that_fails_is_dialed_less_and_less_often_and_then_forgotten() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    for minutes in [1, 2, 4, 8] {
        assert_eq!(client.fail_dial(ADDR), []);
        client.redials_after(minutes);
    }
    assert_eq!(client.fail_dial(ADDR), []);
    assert_eq!(client.wait(60 * 60), []);

    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
    assert_eq!(client.fail_dial(ADDR), []);
    client.redials_after(1);
}

#[test]
fn connection_that_is_lost_within_the_first_redial_is_a_failure() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    for minutes in [1, 2, 4, 8] {
        let a = client.connect_dial(ADDR, &[]);
        assert_eq!(client.wait(59), []);
        assert_eq!(client.disconnect(a), []);
        client.redials_after(minutes);
    }
    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.wait(60 * 60), []);
}

#[test]
fn connection_that_lasts_clears_the_failures() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    for minutes in [1, 2, 4, 8] {
        client.fail_dial(ADDR);
        client.redials_after(minutes);
    }

    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(a), []);
    client.redials_after(1);
    for minutes in [1, 2, 4, 8] {
        client.fail_dial(ADDR);
        client.redials_after(minutes);
    }
}

#[test]
fn address_is_forgotten_at_once_if_it_is_never_dialed_again() {
    let config = SwarmConfig {
        connecting: ConnectConfig {
            first_redial: NonZeroDuration::MAX,
            ..patient().connecting
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    client.find(ADDR);
    assert_eq!(client.fail_dial(ADDR), []);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);

    let a = client.connect_dial(ADDR, &[]);
    client.wait(60 * 60);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
}

#[test]
fn address_of_a_peer_that_dialed_us_is_not_dialed_while_any_session_has_it() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.find(ADDR), []);

    client.disconnect(a);
    assert_eq!(client.find(ADDR), []);

    client.disconnect(b);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
}

#[test]
fn peer_that_dialed_us_is_dialed_when_it_left_only_if_its_address_was_found() {
    let mut client = Client::with_default_config((1, 1));
    let a = client.connect(&[]);
    client.disconnect(a);
    assert_eq!(client.wait(60 * 60), []);

    client.find(ADDR);
    client.fail_dial(ADDR);
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.wait(60 * 60), []);
    client.disconnect(a);
    assert_eq!(client.wait(60 * 60), []);
    client.disconnect(b);
    client.redials_after(1);
}

#[test]
fn dial_that_fails_after_the_peer_dialed_us_changes_nothing() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    let a = client.connect(&[]);
    assert_eq!(client.fail_dial(ADDR), []);
    assert_eq!(client.wait(60 * 60), []);
    client.disconnect(a);
    client.redials_after(1);

    // Or even after it has left again
    let a = client.connect(&[]);
    client.disconnect(a);
    assert_eq!(client.fail_dial(ADDR), []);
    client.redials_after(1);
}

#[test]
fn nobody_is_dialed_while_there_are_enough_peers() {
    let mut client = Client::with_max_peers(2);
    let [first, second, third] = addrs();
    let a = client.connect(&[]);
    assert_eq!(client.find(first), [client.dial(first)]);
    assert_eq!(client.find(second), []);
    assert_eq!(client.find(third), []);

    // Every place that gets free is used at once
    assert_eq!(client.fail_dial(first), [client.dial(second)]);
    let b = client.dials[&second];
    assert_eq!(client.handle(Event::Connected(b)), []);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(b), [client.dial(third)]);

    // Peers that dial us get in anyway, and take the places of others
    let [c, d] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.fail_dial(third), []);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.disconnect(c), [client.dial(first)]);
    assert_eq!(client.disconnect(d), [client.dial(second)]);
}

#[test]
fn address_that_is_due_first_is_dialed_first() {
    let mut client = Client::with_max_peers(1);
    let [first, second, third] = addrs();
    client.find(second);
    client.wait(1);
    assert_eq!(client.find(third), []);
    client.wait(1);
    assert_eq!(client.find(first), []);
    assert_eq!(client.fail_dial(second), [client.dial(third)]);

    // `second` is due again now, but `first` has waited for longer
    assert_eq!(client.wait(60), []);
    assert_eq!(client.fail_dial(third), [client.dial(first)]);
    assert_eq!(client.fail_dial(first), [client.dial(second)]);
}

#[test]
fn new_addresses_are_ignored_while_the_list_is_full() {
    let config = SwarmConfig {
        connecting: ConnectConfig {
            max_peers: non_zero(1),
            max_failed_dials: NonZeroU32::MIN,
            max_addresses: non_zero(2),
            ..patient().connecting
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    let [first, second, third] = addrs();
    client.find(first);
    client.find(second);
    assert_eq!(client.find(third), []);

    // The first is forgotten, which makes room for another
    assert_eq!(client.fail_dial(first), [client.dial(second)]);
    assert_eq!(client.find(first), []);
    assert_eq!(client.find(third), []);
    assert_eq!(client.fail_dial(second), [client.dial(first)]);
    assert_eq!(client.fail_dial(first), []);
}

#[test]
fn a_peer_that_dials_us_is_let_in_while_there_is_room() {
    let mut client = Client::with_max_connections(non_zero(2));
    let [first, second, third] = addrs();
    let [a, b] = [client.is_let_in(first), client.is_let_in(second)];
    assert_ne!(a, b);
    assert_eq!(client.incoming(third), [Command::Refuse(third)]);
}

#[test]
fn a_place_is_taken_until_the_connection_has_ended() {
    let mut client = Client::with_max_connections(non_zero(1));
    let a = client.is_let_in(ADDR);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
    assert_eq!(client.handle(Event::ConnectFailed(a)), []);

    let b = client.connect(&[]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
    // It has every piece, as we do
    assert_eq!(client.have(b, 0), [hang_up(b)]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
    assert_eq!(client.disconnect(b), []);
    client.is_let_in(ADDR);
}

#[test]
fn an_address_that_is_due_waits_for_a_place_and_goes_first() {
    let mut client = Client::with_max_connections(non_zero(1));
    let [first, second] = addrs();
    let a = client.is_let_in(ADDR);
    assert_eq!(client.find(first), []);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.handle(Event::ConnectFailed(a)), [client.dial(first)]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);

    assert_eq!(client.find(second), []);
    let b = client.connect_dial(first, &[]);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(b), [client.dial(second)]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
}

#[test]
fn an_address_that_got_due_goes_before_a_peer_that_dials_us() {
    let mut client = Client::with_max_connections(non_zero(1));
    client.find(ADDR);
    client.fail_dial(ADDR);
    assert_eq!(client.wait(59), []);
    // Before the next tick
    client.now += Duration::from_secs(1);
    assert_eq!(
        client.incoming(OTHER_ADDR),
        [client.dial(ADDR), Command::Refuse(OTHER_ADDR)]
    );
}

#[test]
fn a_peer_that_fails_to_shake_hands_says_nothing_about_its_address() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    // Neither while we dial it
    let a = client.is_let_in(ADDR);
    assert_eq!(client.handle(Event::ConnectFailed(a)), []);
    assert_eq!(client.wait(5), []);
    assert_eq!(client.fail_dial(ADDR), []);

    // Nor while it waits
    assert_eq!(client.wait(30), []);
    let b = client.is_let_in(ADDR);
    assert_eq!(client.handle(Event::ConnectFailed(b)), []);
    assert_eq!(client.wait(29), []);
    assert_eq!(client.wait(1), [client.dial(ADDR)]);
    assert_eq!(client.fail_dial(ADDR), []);
    client.redials_after(2);
}

#[test]
fn without_a_limit_everybody_gets_in() {
    let mut client = Client::with_max_connections(NonZeroUsize::MAX);
    let [found] = addrs();
    for _ in 0..1000 {
        client.is_let_in(ADDR);
    }
    assert_eq!(client.find(found), [client.dial(found)]);
}

#[test]
fn the_config_says_how_long_a_connection_may_take() {
    let timeout = Duration::from_secs(3);
    let config = SwarmConfig {
        connecting: ConnectConfig {
            connect_timeout: timeout,
            ..patient().connecting
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);

    let commands = client.find(ADDR);
    let id = client.dials[&ADDR];
    let addr = ADDR;
    assert_eq!(commands, [Command::Dial { id, addr, timeout }]);
    let commands = client.incoming(OTHER_ADDR);
    let [Command::Accept { id, .. }] = commands[..] else {
        panic!("it is not let in: {commands:?}");
    };
    let addr = OTHER_ADDR;
    assert_eq!(commands, [Command::Accept { id, addr, timeout }]);
}

#[test]
fn our_bitfield_is_the_first_message() {
    let mut client = Client::new((3, 1), &[0, 2], patient());
    let a = client.is_let_in(ADDR);
    assert_eq!(
        client.handle(Event::Connected(a)),
        [Command::Send(a, ToPeer::Bitfield(client.pieces(&[0, 2])))]
    );
}

#[test]
fn no_bitfield_is_sent_when_we_have_nothing() {
    let mut client = Client::with_default_config((3, 1));
    let a = client.is_let_in(ADDR);
    assert_eq!(client.handle(Event::Connected(a)), []);
}
