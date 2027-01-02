//! Tests that start `svn`. Not among the unit tests: a starting process briefly holds copies of
//! all open files, so caches that other tests have just unlocked would still seem to be in use.

use std::net::TcpListener;
use std::thread;

use fuse_svn::svn::{SvnBackend, SvnCli};

#[test]
fn cancelling_kills_running_processes() {
    // A server that accepts connections but never answers.
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("svn://{}/repo", server.local_addr().unwrap());
    let svn = SvnCli::default();
    thread::scope(|scope| {
        let info = scope.spawn(|| svn.info(&url, None));
        let _connection = server.accept().unwrap();
        svn.cancel();
        let error = info.join().unwrap().unwrap_err();
        assert_eq!(error.to_string(), "svn info was cancelled");
    });
}
