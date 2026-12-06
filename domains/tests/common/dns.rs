//! A DNS server on 127.0.0.1 that answers TXT queries with the records the tests set. It runs on
//! its own thread for the whole test process; tests set records for names of their own.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};

use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::rdata::TXT;
use hickory_proto::rr::{RData, Record};

/// What the server answers for a name.
#[derive(Debug, Clone)]
pub(crate) enum Answer {
    /// These TXT values.
    Txt(Vec<String>),
    /// `SERVFAIL`, as a broken DNS server would.
    Fail,
}

struct Server {
    address: SocketAddr,
    answers: Mutex<HashMap<String, Answer>>,
}

fn server() -> &'static Server {
    static SERVER: OnceLock<Server> = OnceLock::new();
    SERVER.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let address = socket.local_addr().unwrap();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async { serve(tokio::net::UdpSocket::from_std(socket).unwrap()).await });
        });
        Server {
            address,
            answers: Mutex::new(HashMap::new()),
        }
    })
}

/// `TENANCY_DOMAINS_NAMESERVERS` for the server.
pub(crate) fn address() -> String {
    server().address.to_string()
}

/// Answers queries for `name`, such as `_laravel-tenants.app.acme.test`.
pub(crate) fn set(name: &str, answer: Answer) {
    server().answers.lock().unwrap().insert(key(name), answer);
}

/// Answers queries for `name` with `NXDOMAIN` again.
pub(crate) fn remove(name: &str) {
    server().answers.lock().unwrap().remove(&key(name));
}

fn key(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

async fn serve(socket: tokio::net::UdpSocket) {
    let mut buffer = [0; 4096];
    loop {
        let (length, peer) = socket.recv_from(&mut buffer).await.unwrap();
        let Ok(request) = Message::from_vec(&buffer[..length]) else {
            continue;
        };
        let response = answer(&request);
        socket.send_to(&response.to_vec().unwrap(), peer).await.unwrap();
    }
}

fn answer(request: &Message) -> Message {
    let mut response = Message::response(request.metadata.id, request.metadata.op_code);
    response.metadata.recursion_desired = request.metadata.recursion_desired;
    response.metadata.recursion_available = true;
    let Some(query) = request.queries.first().cloned() else {
        return response;
    };
    response.add_query(query.clone());

    let answer = server()
        .answers
        .lock()
        .unwrap()
        .get(&key(&query.name.to_ascii()))
        .cloned();
    match answer {
        Some(Answer::Txt(values)) => {
            for value in values {
                let txt = TXT::try_new(std::iter::once(value.into_bytes())).unwrap();
                response.add_answer(Record::from_rdata(query.name.clone(), 0, RData::TXT(txt)));
            }
        }
        Some(Answer::Fail) => response.metadata.response_code = ResponseCode::ServFail,
        None => response.metadata.response_code = ResponseCode::NXDomain,
    }
    response
}
