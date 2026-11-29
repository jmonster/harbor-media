//! BEP 44 lists and announces over a local DHT testnet.

use hm_net::dht::{Dht, Item, infohashes, with_newest};

#[tokio::test(flavor = "multi_thread")]
async fn an_authors_list_round_trips_and_republishes_and_peers_are_found() {
    // A small loopback DHT: one bootstrap node and a few servers.
    let first = Dht::start("127.0.0.1:0".parse().unwrap(), Some(&[]), true).unwrap();
    let bootstrap = vec![first.local_addr().await.to_string()];
    let mut servers = Vec::new();
    for _ in 0..4 {
        servers.push(Dht::start("127.0.0.1:0".parse().unwrap(), Some(&bootstrap), true).unwrap());
    }
    for s in &servers {
        assert!(s.bootstrapped().await);
    }
    let author = Dht::start("127.0.0.1:0".parse().unwrap(), Some(&bootstrap), false).unwrap();
    let node = Dht::start("127.0.0.1:0".parse().unwrap(), Some(&bootstrap), false).unwrap();
    assert!(author.bootstrapped().await && node.bootstrapped().await);
    let seed = [5u8; 32];
    let key = hm_core::sign::public_key(&seed);
    let value = with_newest(&[[2; 32]], [1; 32]);
    let signature = hm_core::sign::sign(&seed, &Item::signable(1, &value));
    let item = Item { key, seq: 1, value: value.clone(), signature };
    author.put(&item).await.unwrap();
    let got = node.get(&key).await.unwrap();
    assert_eq!(got, item);
    assert_eq!(infohashes(&got.value), vec![[1; 32], [2; 32]]);
    // Anyone holding the signed item can store it again; a forged one is refused.
    node.put(&got).await.unwrap();
    let mut forged = got.clone();
    forged.value = with_newest(&[], [9; 32]);
    assert!(node.put(&forged).await.is_err());

    let ih = [7u8; 32];
    author.announce(&ih, 6881).await.unwrap();
    let peers = node.peers(&ih).await;
    assert!(peers.iter().any(|p| p.port() == 6881), "{peers:?}");
}
