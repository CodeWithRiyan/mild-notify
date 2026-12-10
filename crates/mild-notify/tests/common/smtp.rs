//! A minimal SMTP server for tests. It speaks enough SMTP for lettre, records
//! every message it accepts, and can be told to reject mail.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
pub struct FakeSmtp {
    pub port: u16,
    received: Arc<Mutex<Vec<String>>>,
    /// Reply to `MAIL FROM` instead of 250, e.g. `451 4.3.0 Try again later`.
    reject: Arc<Mutex<Option<String>>>,
}

impl FakeSmtp {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = FakeSmtp {
            port: listener.local_addr().unwrap().port(),
            received: Arc::default(),
            reject: Arc::default(),
        };
        let accept = server.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let session = accept.clone();
                tokio::spawn(async move {
                    let _ = session.session(socket).await;
                });
            }
        });
        server
    }

    /// `Some("550 5.1.1 No such user")` rejects every message; `None` accepts.
    pub fn reject_with(&self, reply: Option<&str>) {
        *self.reject.lock().unwrap() = reply.map(str::to_owned);
    }

    /// The DATA of every accepted message.
    pub fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }

    fn mail_from_reply(&self) -> String {
        self.reject
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "250 2.1.0 OK".into())
    }

    async fn session(&self, socket: TcpStream) -> std::io::Result<()> {
        let (read, mut write) = socket.into_split();
        let mut read = BufReader::new(read);
        write.write_all(b"220 fake.smtp ESMTP ready\r\n").await?;
        let mut line = String::new();
        loop {
            line.clear();
            if read.read_line(&mut line).await? == 0 {
                return Ok(());
            }
            let cmd = line.trim_end().to_ascii_uppercase();
            let reply = if cmd.starts_with("EHLO") {
                "250-fake.smtp\r\n250 8BITMIME".to_owned()
            } else if cmd.starts_with("HELO") {
                "250 fake.smtp".to_owned()
            } else if cmd.starts_with("MAIL FROM") {
                self.mail_from_reply()
            } else if cmd.starts_with("RCPT TO") {
                "250 2.1.5 OK".to_owned()
            } else if cmd == "DATA" {
                write
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await?;
                let mut data = String::new();
                loop {
                    let mut l = String::new();
                    if read.read_line(&mut l).await? == 0 {
                        return Ok(());
                    }
                    if l == ".\r\n" {
                        break;
                    }
                    data.push_str(l.strip_prefix('.').unwrap_or(&l));
                }
                self.received.lock().unwrap().push(data);
                "250 2.0.0 queued".to_owned()
            } else if cmd.starts_with("RSET") || cmd.starts_with("NOOP") {
                "250 2.0.0 OK".to_owned()
            } else if cmd.starts_with("QUIT") {
                write.write_all(b"221 2.0.0 Bye\r\n").await?;
                return Ok(());
            } else {
                "502 5.5.2 Command not recognized".to_owned()
            };
            write.write_all(format!("{reply}\r\n").as_bytes()).await?;
        }
    }
}
