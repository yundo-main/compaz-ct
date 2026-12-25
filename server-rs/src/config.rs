//! 환경변수 기반 설정. 파이썬 서버와 같은 변수 이름을 쓴다.

use crate::accounts::{Accounts, random_bytes};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone)]
pub struct Config {
    pub secret: Vec<u8>,
    /// 계정 DB. `from_env`는 메모리 DB로 시작하고, 서버는 `open_db`로 파일을 연다.
    pub accounts: Arc<Accounts>,
    pub recordings_dir: PathBuf,
    /// 영상 서버가 녹화를 저장하는 폴더(mediamtx.yml의 recordPath). "녹화 폴더 열기"에서 쓴다
    pub video_dir: PathBuf,
    pub chatlog_dir: PathBuf,
    pub upload_dir: PathBuf,
    /// 송출 서버(restream-rs) 주소. 비어 있으면 YouTube 송출 기능이 꺼진다.
    pub restream_url: Option<String>,
    /// 투명 그림판(paint-rs) 실행 파일. 없으면 "화면 그림판" 버튼을 숨긴다.
    pub paint_app: Option<PathBuf>,
    /// 송출 서버와 공유하는 비밀키
    pub restream_secret: String,
    /// 디스코드 API 주소(시험할 때만 바꾼다)
    pub discord_api: String,
    /// HTTPS 화면의 영상 요청을 전달할 영상 서버 주소
    pub media_url: String,
    pub playback_url: String,
    /// 기기에 설치할 로컬 인증기관 인증서(HTTPS를 켰을 때)
    pub ca_pem: Option<String>,
}

/// 계정 DB와 인증서를 두는 곳
pub fn data_dir() -> PathBuf {
    env_or("DATA_DIR", "server/data").into()
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            secret: random_bytes::<32>().to_vec(),
            accounts: Arc::new(Accounts::memory()),
            recordings_dir: env_or("RECORDINGS_DIR", "server/recordings").into(),
            video_dir: env_or("VIDEO_DIR", "recordings/video").into(),
            chatlog_dir: env_or("CHATLOG_DIR", "server/chatlogs").into(),
            upload_dir: env_or("UPLOAD_DIR", "server/uploads").into(),
            restream_url: std::env::var("RESTREAM_URL").ok().map(|u| u.trim_end_matches('/').to_string()).filter(|u| !u.is_empty()),
            paint_app: std::env::var_os("PAINT_APP").map(PathBuf::from),
            restream_secret: env_or("RESTREAM_SECRET", ""),
            discord_api: env_or("DISCORD_API", crate::discord::API),
            media_url: env_or("MEDIA_URL", "http://127.0.0.1:8889").trim_end_matches('/').to_string(),
            playback_url: env_or("PLAYBACK_URL", "http://127.0.0.1:9996").trim_end_matches('/').to_string(),
            ca_pem: None,
        }
    }

    /// 계정 DB 파일을 열고 서명 키를 정한다. 환경변수로 강의자 비밀번호를 정했으면 그 계정도 맞춘다.
    pub fn open_db(&mut self) -> Result<(), String> {
        let path = data_dir().join("lecture.db");
        let db = Accounts::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if env_or("RESET_STAFF", "") == "1" {
            db.remove_staff();
            println!("강의자 계정을 지웠습니다. 이 컴퓨터에서 접속해 새로 만드세요. (수강생 계정은 그대로입니다)");
        }
        self.secret = match env_or("LECTURE_SECRET", "") {
            s if s.is_empty() || s == "dev-secret-change-me" => db.secret(),
            s => s.into_bytes(),
        };
        let mut staff = vec![
            ("teacher".to_string(), env_or("TEACHER_PASSWORD", ""), "teacher"),
            ("admin".to_string(), env_or("ADMIN_PASSWORD", ""), "admin"),
        ];
        // 강의자 계정 추가: TEACHER_ACCOUNTS="아이디:비밀번호,아이디2:비밀번호2"
        let extra = env_or("TEACHER_ACCOUNTS", "");
        staff.extend(extra.split(',').filter_map(|p| p.split_once(':')).map(|(id, pw)| (id.trim().to_string(), pw.to_string(), "teacher")));
        for (id, pw, role) in staff.iter().filter(|(_, pw, _)| !pw.is_empty()) {
            if let Err(e) = crate::accounts::check_password(pw).and_then(|_| db.ensure_staff(id, pw, role)) {
                eprintln!("환경변수로 정한 계정 '{id}'을(를) 만들지 못했습니다: {e}");
            }
        }
        let rec = db.records();
        rec.close_dangling();
        match rec.import(&self.chatlog_dir, &self.recordings_dir) {
            Ok(0) => {}
            Ok(n) => println!("예전 기록 {n}건을 DB로 복사했습니다(원본 파일은 그대로 둡니다)."),
            Err(e) => eprintln!("예전 기록을 다 옮기지 못했습니다. 다음에 켤 때 다시 합니다: {e}"),
        }
        self.accounts = Arc::new(db);
        Ok(())
    }
}
