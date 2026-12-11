#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    use socketcan::{CanSocket, Socket};

    let Some(interface) = std::env::args().nth(1) else {
        return std::process::Command::new("ip")
            .args(["-details", "link", "show", "type", "can"])
            .status()
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!("ip exited with {status}")))
                }
            });
    };

    let socket = CanSocket::open(&interface)?;
    loop {
        println!("{:?}", socket.read_frame()?);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("This SocketCAN example requires Linux.");
    std::process::ExitCode::FAILURE
}
