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

	fmt.Println()

	res, err := http.Get(url)
	if err != nil {
		log.Fatal(err)
	}
	defer res.Body.Close()

	fmt.Println("HEADERS:")
	res.Header.Write(os.Stdout)

	if res.StatusCode > 299 {
		body, _ := io.ReadAll(res.Body)
		log.Fatalf("GET failed with status code -- %d -- and \n body -- %s\n",
			res.StatusCode, body)
	}

	f, err := os.Create(filename)
	if err != nil {
		log.Fatal(err)
	}
	defer f.Close()

	written, err := io.Copy(f, res.Body)
	if err != nil {
		log.Fatal(err)
	}

	fmt.Println("\n\ndownload job finished")
	fmt.Printf("response type: %s\n", res.Header.Get("Content-Type"))
	fmt.Printf("wrote %d bytes!\n", written)
}
