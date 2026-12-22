// The finch answers in SQL.
const finch = document.querySelector(".finch");
const tweet = finch.querySelector(".tweet");
const songs = ["SELECT 'tweet';", "SELECT * FROM seeds;", "COMMIT; -- to the bit", "DROP TABLE cats;"];
let song = 0;
let quiet;

finch.addEventListener("click", () => {
  tweet.textContent = songs[song++ % songs.length];
  finch.classList.remove("hop");
  void finch.offsetWidth; // restart the hop
  finch.classList.add("hop");
  clearTimeout(quiet);
  quiet = setTimeout(() => (tweet.textContent = ""), 2200);
});
