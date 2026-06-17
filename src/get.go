package main

import (
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
)

func main() {
	var url string
	var filename string

	fmt.Println("URL for download: ")
	fmt.Scanln(&url)

	fmt.Println("Filename to save as: ")
	fmt.Scanln(&filename)

	res, err := http.Get(url)
	if err != nil {
		log.Fatal(err)
	}
	body, err := io.ReadAll(res.Body)
	defer res.Body.Close()
	if res.StatusCode > 299 {
		log.Fatalf("GET failed with status code -- %d -- and \n body -- %s\n", res.StatusCode, res.Body)
	}
	errf := os.WriteFile(filename, body, 0644)
	if errf != nil {
		log.Fatal(errf)
	}
	fmt.Println("download job finished")
	fmt.Printf("response type: %s", res.Header.Get("Content-Type"))
}
